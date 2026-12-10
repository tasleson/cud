//! One model request, as the classifier and the injection probe make it: no tools, a bound
//! on time and on output, usage accounted whichever way it ends.

use codeforme_core::{
    Assembler, CHARS_PER_TOKEN, CancellationToken, ChatRequest, ContentBlock, Message, Provider,
    RequestHints, StopReason,
};
use codeforme_usage::TokenUsage;
use futures::StreamExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A model request made on the way, to be billed.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelUse {
    pub provider: String,
    pub model: String,
    pub usage: TokenUsage,
    /// How long the request took, from sending it to the last byte of the reply. Zero for
    /// a request that was still in flight when it was dropped. Evaluation runs report it.
    pub elapsed: Duration,
}

/// Why a request produced no reply.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AskError {
    #[error("the request failed: {0}")]
    Request(String),
    #[error("no answer within {0} seconds")]
    Timeout(u64),
    #[error("interrupted")]
    Cancelled,
}

/// What came back from one request.
pub(crate) struct Reply {
    pub text: String,
    pub reasoning: String,
    pub stop: StopReason,
}

/// The requests of one job (a classification, a probe). If the job is dropped half way (the
/// run was cancelled) whatever is on the book moves to the asker's `unbilled`, so no tokens
/// are lost.
pub(crate) struct Book {
    pub used: Vec<ModelUse>,
    /// A request that has been sent and not yet settled, at its estimated cost.
    in_flight: Option<ModelUse>,
    unbilled: Arc<Mutex<Vec<ModelUse>>>,
}

impl Drop for Book {
    fn drop(&mut self) {
        let left: Vec<ModelUse> = self.used.drain(..).chain(self.in_flight.take()).collect();
        if !left.is_empty() {
            self.unbilled.lock().unwrap().extend(left);
        }
    }
}

/// A provider, a model and a time limit: what it takes to ask one question.
pub(crate) struct ModelAsker {
    unbilled: Arc<Mutex<Vec<ModelUse>>>,
    provider: Arc<dyn Provider>,
    provider_name: String,
    model: String,
    timeout: Duration,
}

impl ModelAsker {
    pub fn new(
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        timeout: Duration,
    ) -> ModelAsker {
        ModelAsker {
            unbilled: Arc::default(),
            provider_name: provider.name().to_string(),
            provider,
            model: model.into(),
            timeout,
        }
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub fn describe(&self) -> String {
        format!("{}/{}", self.provider_name, self.model)
    }

    pub fn book(&self) -> Book {
        Book {
            used: Vec::new(),
            in_flight: None,
            unbilled: self.unbilled.clone(),
        }
    }

    /// Requests of jobs that were dropped before they finished, handed over once.
    pub fn take_unbilled(&self) -> Vec<ModelUse> {
        std::mem::take(&mut *self.unbilled.lock().unwrap())
    }

    fn request(&self, system: &str, instruction: &str, max_tokens: u32) -> ChatRequest {
        ChatRequest {
            model: self.model.clone(),
            system: system.to_string(),
            messages: vec![Message::user_text(instruction)],
            tools: Vec::new(),
            max_tokens: Some(max_tokens),
            hints: RequestHints {
                cache_system: true,
                no_thinking: true,
            },
        }
    }

    fn billed(&self, usage: TokenUsage, elapsed: Duration) -> ModelUse {
        ModelUse {
            provider: self.provider_name.clone(),
            model: self.model.clone(),
            usage,
            elapsed,
        }
    }

    /// One request. The usage goes into `book` however it ends, as an estimate where the
    /// server reported none.
    pub async fn ask(
        &self,
        system: &str,
        instruction: &str,
        max_tokens: u32,
        cancel: &CancellationToken,
        book: &mut Book,
    ) -> Result<Reply, AskError> {
        let started = Instant::now();
        let request = self.request(system, instruction, max_tokens);
        let est_input =
            (system.chars().count() + instruction.chars().count()) as u64 / CHARS_PER_TOKEN + 1;
        book.in_flight = Some(self.billed(
            TokenUsage {
                input: est_input,
                estimated: true,
                ..TokenUsage::default()
            },
            Duration::ZERO,
        ));
        let mut asm = Assembler::new();
        let work = async {
            let mut stream = self
                .provider
                .stream(request)
                .await
                .map_err(|e| AskError::Request(e.to_string()))?;
            while let Some(event) = stream.next().await {
                asm.push(event.map_err(|e| AskError::Request(e.to_string()))?);
            }
            Ok(())
        };
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AskError::Cancelled),
            r = tokio::time::timeout(self.timeout, work) => match r {
                Ok(r) => r,
                Err(_) => Err(AskError::Timeout(self.timeout.as_secs())),
            },
        };
        let estimate = |asm: &Assembler| TokenUsage {
            input: est_input,
            output: asm.streamed_chars().div_ceil(CHARS_PER_TOKEN),
            estimated: true,
            ..TokenUsage::default()
        };
        book.in_flight = None;
        let elapsed = started.elapsed();
        if let Err(e) = outcome {
            // the request may have reached the server, so its prompt is billed
            let usage = if asm.saw_usage() {
                asm.usage()
            } else {
                estimate(&asm)
            };
            book.used.push(self.billed(usage, elapsed));
            return Err(e);
        }
        let (reported, saw) = (asm.usage(), asm.saw_usage());
        let fallback = estimate(&asm);
        let assembled = asm
            .finish()
            .map_err(|e| AskError::Request(e.to_string()))
            .inspect_err(|_| {
                book.used
                    .push(self.billed(if saw { reported } else { fallback }, elapsed))
            })?;
        book.used.push(self.billed(
            if assembled.saw_usage {
                assembled.usage
            } else {
                fallback
            },
            elapsed,
        ));
        let reasoning: Vec<&str> = assembled
            .message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
                _ => None,
            })
            .collect();
        Ok(Reply {
            text: assembled.message.text(),
            reasoning: reasoning.join("\n"),
            stop: assembled.stop,
        })
    }
}
