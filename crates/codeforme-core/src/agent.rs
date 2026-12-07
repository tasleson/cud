//! The agent loop: send, stream, run tools, repeat.

use crate::assembler::{Assembler, ToolCall};
use crate::message::{ContentBlock, Message, StopReason};
use crate::provider::{ChatRequest, Provider, ProviderError, StreamEvent};
use crate::tool::{ToolContext, ToolRegistry};
use codeforme_usage::{RequestRecord, UsageTracker};
use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_MAX_ITERATIONS: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    pub system: String,
    /// Output cap per request; `None` leaves it to the provider default.
    pub max_tokens: Option<u32>,
    /// Guard against runaway tool loops.
    pub max_iterations: usize,
}

impl AgentConfig {
    pub fn new(model: impl Into<String>, system: impl Into<String>) -> Self {
        AgentConfig {
            model: model.into(),
            system: system.into(),
            max_tokens: None,
            max_iterations: DEFAULT_MAX_ITERATIONS,
        }
    }
}

/// Progress notifications for UIs.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        name: String,
        is_error: bool,
        content: String,
    },
    Request {
        record: RequestRecord,
    },
}

/// Why the loop stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FinishReason {
    EndTurn,
    MaxTokens,
    Refusal {
        category: Option<String>,
    },
    BudgetExceeded,
    MaxIterations,
    /// The caller cancelled (e.g. Ctrl-C); usage of the partial request is still recorded.
    Cancelled,
    /// The model stopped for a reason the loop does not continue from.
    Other {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct RunOutcome {
    pub finish: FinishReason,
    /// Number of model requests made.
    pub iterations: usize,
}

pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    ctx: ToolContext,
    config: AgentConfig,
    usage: UsageTracker,
    cancel: CancellationToken,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        ctx: ToolContext,
        config: AgentConfig,
        usage: UsageTracker,
    ) -> Agent {
        Agent {
            provider,
            tools,
            ctx,
            config,
            usage,
            cancel: CancellationToken::new(),
        }
    }

    /// Cancelling this token stops the run at the next await point.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Agent {
        self.cancel = cancel;
        self
    }

    pub fn usage(&self) -> &UsageTracker {
        &self.usage
    }

    /// Run until the model finishes or a guard trips. `messages` is extended in place
    /// so callers can continue the conversation.
    pub async fn run(
        &mut self,
        messages: &mut Vec<Message>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<RunOutcome, AgentError> {
        let mut iterations = 0;
        loop {
            if self.usage.budget_exceeded() {
                return Ok(RunOutcome {
                    finish: FinishReason::BudgetExceeded,
                    iterations,
                });
            }
            if iterations >= self.config.max_iterations {
                return Ok(RunOutcome {
                    finish: FinishReason::MaxIterations,
                    iterations,
                });
            }
            iterations += 1;

            let request = ChatRequest {
                model: self.config.model.clone(),
                system: self.config.system.clone(),
                messages: messages.clone(),
                tools: self.tools.specs(),
                max_tokens: self.config.max_tokens,
            };
            let cancelled = RunOutcome {
                finish: FinishReason::Cancelled,
                iterations,
            };
            let mut stream = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Ok(cancelled),
                r = self.provider.stream(request) => r?,
            };
            let mut asm = Assembler::new();
            let mut stream_err = None;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        // Tokens already reported (e.g. message_start) were still billed.
                        self.record_partial(asm.usage(), on_event);
                        return Ok(cancelled);
                    }
                    next = stream.next() => next,
                };
                let Some(ev) = next else { break };
                match ev {
                    Ok(ev) => {
                        match &ev {
                            StreamEvent::TextDelta(t) => {
                                on_event(AgentEvent::Text { text: t.clone() })
                            }
                            StreamEvent::ThinkingDelta(t) => {
                                on_event(AgentEvent::Thinking { text: t.clone() })
                            }
                            _ => {}
                        }
                        asm.push(ev);
                    }
                    Err(e) => {
                        stream_err = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = stream_err {
                // Tokens were still spent; account for them before failing.
                self.record_partial(asm.usage(), on_event);
                return Err(e.into());
            }
            let partial = asm.usage();
            let assembled = match asm.finish() {
                Ok(a) => a,
                Err(e) => {
                    // The stream ended without a stop reason, but tokens were billed.
                    self.record_partial(partial, on_event);
                    return Err(e.into());
                }
            };
            self.record(assembled.usage, on_event);

            let mut message = assembled.message;
            if assembled.stop != StopReason::ToolUse {
                // A tool_use cut off by max_tokens (or similar) is unusable and would
                // leave the history without a matching tool_result.
                message
                    .content
                    .retain(|b| !matches!(b, ContentBlock::ToolUse { .. }));
            }
            // Unsigned thinking cannot be sent back, so a message holding only that
            // would serialize to empty content, which providers reject.
            let sendable = message.content.iter().any(
                |b| !matches!(b, ContentBlock::Thinking { signature, .. } if signature.is_empty()),
            );
            if sendable {
                messages.push(message);
            }

            match assembled.stop {
                StopReason::ToolUse if !assembled.calls.is_empty() => {
                    let results = tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => return Ok(cancelled),
                        r = self.run_tools(assembled.calls, on_event) => r,
                    };
                    messages.push(Message::user(results));
                }
                StopReason::ToolUse => {
                    return Ok(RunOutcome {
                        finish: FinishReason::Other {
                            reason: "tool_use without tool calls".into(),
                        },
                        iterations,
                    });
                }
                StopReason::PauseTurn => {}
                StopReason::EndTurn => {
                    return Ok(RunOutcome {
                        finish: FinishReason::EndTurn,
                        iterations,
                    });
                }
                StopReason::MaxTokens => {
                    return Ok(RunOutcome {
                        finish: FinishReason::MaxTokens,
                        iterations,
                    });
                }
                StopReason::Refusal { category } => {
                    return Ok(RunOutcome {
                        finish: FinishReason::Refusal { category },
                        iterations,
                    });
                }
                StopReason::StopSequence => {
                    return Ok(RunOutcome {
                        finish: FinishReason::Other {
                            reason: "stop_sequence".into(),
                        },
                        iterations,
                    });
                }
                StopReason::Other { reason } => {
                    return Ok(RunOutcome {
                        finish: FinishReason::Other { reason },
                        iterations,
                    });
                }
            }
        }
    }

    /// Record usage from an interrupted request, if any tokens were reported.
    fn record_partial(
        &mut self,
        usage: codeforme_usage::TokenUsage,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        if usage != codeforme_usage::TokenUsage::default() {
            self.record(usage, on_event);
        }
    }

    fn record(
        &mut self,
        usage: codeforme_usage::TokenUsage,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        let record = self
            .usage
            .record(self.provider.name(), &self.config.model, usage);
        on_event(AgentEvent::Request { record });
    }

    /// Run all calls concurrently; results come back in call order, all in one list.
    async fn run_tools(
        &self,
        calls: Vec<ToolCall>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Vec<ContentBlock> {
        for c in &calls {
            on_event(AgentEvent::ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                input: c.input.clone().unwrap_or(Value::Null),
            });
        }
        let futs = calls.iter().map(|c| self.run_one(c));
        let results = futures::future::join_all(futs).await;
        calls
            .into_iter()
            .zip(results)
            .map(|(call, (content, is_error))| {
                on_event(AgentEvent::ToolResult {
                    id: call.id.clone(),
                    name: call.name,
                    is_error,
                    content: content.clone(),
                });
                ContentBlock::ToolResult {
                    tool_use_id: call.id,
                    content,
                    is_error,
                }
            })
            .collect()
    }

    async fn run_one(&self, call: &ToolCall) -> (String, bool) {
        let input = match &call.input {
            Ok(v) => v.clone(),
            Err(e) => return (e.clone(), true),
        };
        let Some(tool) = self.tools.get(&call.name) else {
            return (format!("unknown tool `{}`", call.name), true);
        };
        match tool.call(input, &self.ctx).await {
            Ok(out) => (out.content, false),
            Err(e) => (e.to_string(), true),
        }
    }
}
