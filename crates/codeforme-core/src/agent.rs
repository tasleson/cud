//! The agent loop: send, stream, run tools, repeat.

use crate::assembler::{Assembler, ToolCall};
use crate::compact::{
    Compaction, CompactionConfig, CompactionMeta, CompactionReport, apply_compaction,
    plan_compaction, should_compact, summary_message_for, summary_request, transcript_budget,
};
use crate::message::{ContentBlock, Message, StopReason};
use crate::provider::{ChatRequest, Provider, ProviderError, RequestHints, StreamEvent};
use crate::screen::{
    Finding, LlmCheck, OutputScreen, OutputTrust, ScreenRequest, Screened, append_escape_note,
    append_notice, escape_notice_markers,
};
use crate::tool::{GateReport, ToolContext, ToolGate, ToolRegistry, VerdictReport};
use codeforme_usage::{RequestKind, RequestRecord, TokenUsage, UsageTracker};
use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Heuristic for estimates when the server reports no usage: about 4 characters per
/// token, a common rule of thumb for English text and code. Deliberately simple.
pub const CHARS_PER_TOKEN: u64 = 4;
pub const DEFAULT_MAX_ITERATIONS: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

/// Why a compaction did not happen. The conversation is unchanged in every case.
#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error("nothing to compact yet: the conversation is too short to replace any of it")]
    NothingToCompact,
    #[error("the session budget is used up, so there is no room for a summary request")]
    BudgetExceeded,
    #[error("the summary request failed: {0}")]
    Provider(#[from] ProviderError),
    #[error("the model returned an empty summary")]
    EmptySummary,
    #[error("the summary was cut off at the output token limit; raise `max_tokens` and try again")]
    Truncated,
    #[error("the model did not write a summary: {0}")]
    Declined(String),
    #[error(
        "the summary is about as long as the part it would replace, so nothing was saved; \
         the conversation is unchanged (`compact_keep_turns` sets how much stays verbatim)"
    )]
    NotSmaller,
    #[error("interrupted")]
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    pub system: String,
    /// Output cap per request; `None` leaves it to the provider default.
    pub max_tokens: Option<u32>,
    /// Guard against runaway tool loops.
    pub max_iterations: usize,
    pub compaction: CompactionConfig,
}

impl AgentConfig {
    pub fn new(model: impl Into<String>, system: impl Into<String>) -> Self {
        AgentConfig {
            model: model.into(),
            system: system.into(),
            max_tokens: None,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            compaction: CompactionConfig::default(),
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
    /// How long a model request that ran to the end of its stream took. Sent after the
    /// request's [`AgentEvent::Request`]; not sent for a cancelled or failed request, or
    /// one that streamed no content.
    Timing(RequestTiming),
    /// The auto-mode classifier decided about a call (see `permissions.mode`).
    Verdict(VerdictReport),
    /// A tool result looked like a prompt injection and got a notice appended (see
    /// `permissions.injection_probe`). `name` is the tool.
    Injection {
        id: String,
        name: String,
        signals: Vec<String>,
        score: u32,
        llm: LlmCheck,
    },
    /// A summary request is about to be made (see [`Agent::compact`]).
    CompactionStarted {
        automatic: bool,
    },
    /// Older turns were replaced by a summary. Token counts are estimates built on the
    /// last usage the server reported.
    Compacted {
        automatic: bool,
        tokens_before: u64,
        tokens_after: u64,
        replaced: usize,
    },
    /// An automatic compaction did not happen; the conversation is unchanged and the
    /// turn goes on.
    CompactionFailed {
        error: String,
    },
}

/// Output rates over a shorter window than this are noise (one chunk can hold many tokens).
const MIN_RATE_WINDOW_MS: u64 = 250;

/// Wall-clock timing of one streamed model request, measured with a monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RequestTiming {
    /// Time to first token: from just before the request was sent to the first streamed
    /// content event (text, thinking or the start of a tool call). Usage snapshots and
    /// signatures do not count, since a server may send those before generating anything.
    pub ttft_ms: u64,
    /// From the first content event to the end of the stream.
    pub stream_ms: u64,
}

impl RequestTiming {
    pub fn new(ttft: Duration, stream: Duration) -> RequestTiming {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        RequestTiming {
            ttft_ms: ms(ttft),
            stream_ms: ms(stream),
        }
    }

    pub fn ttft(&self) -> Duration {
        Duration::from_millis(self.ttft_ms)
    }

    /// Output tokens per second over the streaming window, given the output tokens the
    /// server reported for the request. `None` when the window is too short to mean
    /// anything. It counts every output token (reasoning included), so a server that
    /// thinks before it streams, without showing it, overstates the rate.
    pub fn tokens_per_sec(&self, output_tokens: u64) -> Option<f64> {
        if self.stream_ms < MIN_RATE_WINDOW_MS || output_tokens == 0 {
            return None;
        }
        Some(output_tokens as f64 * 1000.0 / self.stream_ms as f64)
    }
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
    /// The permission gate ended the run: auto mode blocked too many calls and nobody could
    /// be asked.
    Halted {
        reason: String,
    },
    /// The caller cancelled (e.g. Ctrl-C); usage of the partial request is still recorded.
    Cancelled,
    /// The model stopped for a reason the loop does not continue from.
    Other {
        reason: String,
    },
}

impl FinishReason {
    /// What to tell the user when the run did not end normally; `None` for a normal end.
    pub fn notice(&self) -> Option<String> {
        Some(match self {
            FinishReason::EndTurn => return None,
            FinishReason::MaxTokens => "stopped: the model hit its output token limit".into(),
            FinishReason::Refusal { category } => format!(
                "the model refused this request (category: {})",
                category.as_deref().unwrap_or("unspecified")
            ),
            FinishReason::BudgetExceeded => "stopped: session budget reached".into(),
            FinishReason::Cancelled => "interrupted".into(),
            FinishReason::MaxIterations => {
                "stopped: maximum number of agent iterations reached".into()
            }
            FinishReason::Halted { reason } => format!("stopped: {reason}"),
            FinishReason::Other { reason } => format!("stopped: {reason}"),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunOutcome {
    pub finish: FinishReason,
    /// Number of model requests made.
    pub iterations: usize,
}

/// What was sent for the current request, for estimating its input.
struct Sent {
    est_input: u64,
    messages: usize,
    kind: RequestKind,
}

/// Automatic compaction within one [`Agent::run`].
#[derive(Default)]
struct AutoCompact {
    /// One succeeded: wait for the server to report the new prompt size before judging
    /// the size again, because until then it is only a guess.
    awaiting_report: bool,
}

pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    ctx: ToolContext,
    config: AgentConfig,
    usage: UsageTracker,
    cancel: CancellationToken,
    gate: Arc<dyn ToolGate>,
    /// Looks at what untrusted tools return before the model does.
    screen: Option<Arc<dyn OutputScreen>>,
    /// Server-reported prompt tokens of the latest request and how many messages it
    /// carried; the baseline for estimating the next request's input.
    last_reported: Option<(u64, usize)>,
    /// Told about every message the loop appends, so a UI can persist the conversation
    /// as it grows.
    on_message: Option<MessageSink>,
    on_compaction: Option<CompactionSink>,
    /// The prompt estimate when an automatic compaction last failed or did not help. While
    /// the prompt has not grown by [`AUTO_RETRY_GROWTH_PCT`] of the window since, every new
    /// prompt would otherwise pay for the same failing summary request again.
    auto_latch: Option<u64>,
}

/// How much the prompt must grow, in percent of the context window, before an automatic
/// compaction that failed is tried again. `/compact` ignores it.
const AUTO_RETRY_GROWTH_PCT: f64 = 10.0;

/// Callback for messages appended to the conversation by [`Agent::run`].
pub type MessageSink = Box<dyn FnMut(&Message) + Send + Sync>;

/// Callback for compactions, called before the conversation is replaced.
pub type CompactionSink = Box<dyn FnMut(&Compaction) + Send + Sync>;

/// Content of the synthetic result for a tool call that was cut short by cancellation.
pub const INTERRUPTED_RESULT: &str =
    "interrupted: the user cancelled before this tool call finished";

/// How the note about undone file changes, added to the user's next message, begins. The
/// UI recognises it by this when it shows a saved conversation.
pub const UNDO_NOTE_PREFIX: &str = "Note: the user undid the file changes from your last ";

/// How the prompt of a review turn begins. The harness writes that prompt, not the user.
pub const REVIEW_PROMPT_PREFIX: &str = "[codeforme review request] ";

/// Whether `text`, a block of a user message, was written by codeforme and not typed by the
/// user: the note about undone changes, the prompt of a review turn, a compaction summary.
/// The saved conversation has no field to mark such a block, and adding one would break the
/// format, so the producers' own fixed prefixes are the marker. Anything that must not take
/// such text for the user's intent (the auto-mode classifier) asks here.
pub fn is_harness_text(text: &str) -> bool {
    text.starts_with(UNDO_NOTE_PREFIX)
        || text.starts_with(REVIEW_PROMPT_PREFIX)
        || crate::compact::is_summary_text(text)
}

impl Agent {
    /// `gate` is consulted before every tool call (permissions) and at the start of each
    /// batch of calls. It is required: pass [`crate::AllowAllGate`] to opt out explicitly.
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        ctx: ToolContext,
        config: AgentConfig,
        usage: UsageTracker,
        gate: Arc<dyn ToolGate>,
    ) -> Agent {
        Agent {
            provider,
            tools,
            ctx,
            config,
            usage,
            cancel: CancellationToken::new(),
            gate,
            screen: None,
            last_reported: None,
            on_message: None,
            on_compaction: None,
            auto_latch: None,
        }
    }

    /// Screen the output of untrusted tools for prompt injection before it enters the
    /// conversation (see [`OutputScreen`]). Without a screen nothing is added to results.
    pub fn with_screen(mut self, screen: Arc<dyn OutputScreen>) -> Agent {
        self.screen = Some(screen);
        self
    }

    /// Cancelling this token stops the run at the next await point.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Agent {
        self.ctx.cancel = cancel.clone();
        self.cancel = cancel;
        self
    }

    /// Replace the cancellation token, e.g. with a fresh one for the next turn of an
    /// interactive session (a cancelled token stays cancelled).
    pub fn set_cancel(&mut self, cancel: CancellationToken) {
        self.ctx.cancel = cancel.clone();
        self.cancel = cancel;
    }

    /// Be told about every message [`Agent::run`] appends (assistant messages and tool
    /// results), in order. The caller's own messages are not reported.
    pub fn with_message_sink(mut self, sink: MessageSink) -> Agent {
        self.on_message = Some(sink);
        self
    }

    /// Be told about every compaction, to save it with the conversation.
    pub fn with_compaction_sink(mut self, sink: CompactionSink) -> Agent {
        self.on_compaction = Some(sink);
        self
    }

    /// Switch provider for later requests (the history is kept as is).
    pub fn set_provider(&mut self, provider: Arc<dyn Provider>) {
        self.provider = provider;
    }

    /// Switch model for later requests.
    pub fn set_model(&mut self, model: impl Into<String>) {
        self.config.model = model.into();
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    pub fn provider_name(&self) -> &str {
        self.provider.name()
    }

    pub fn usage(&self) -> &UsageTracker {
        &self.usage
    }

    fn push(&mut self, messages: &mut Vec<Message>, message: Message) {
        if let Some(sink) = &mut self.on_message {
            sink(&message);
        }
        messages.push(message);
    }

    /// Run until the model finishes or a guard trips. `messages` is extended in place
    /// so callers can continue the conversation.
    pub async fn run(
        &mut self,
        messages: &mut Vec<Message>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<RunOutcome, AgentError> {
        let mut iterations = 0;
        let mut auto = AutoCompact::default();
        loop {
            if self.maybe_compact(messages, &mut auto, on_event).await {
                return Ok(RunOutcome {
                    finish: FinishReason::Cancelled,
                    iterations,
                });
            }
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

            let request = self.request_for(messages);
            let sent = Sent {
                est_input: self.estimate_input(&request),
                messages: request.messages.len(),
                kind: RequestKind::Chat,
            };
            let cancelled = RunOutcome {
                finish: FinishReason::Cancelled,
                iterations,
            };
            let sent_at = Instant::now();
            let mut stream = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    // The request may already have reached the server, so its prompt is
                    // billed: record an input-only estimate.
                    self.settle_and_record(TokenUsage::default(), false, 0, &sent, true, on_event);
                    return Ok(cancelled);
                }
                r = self.provider.stream(request) => r?,
            };
            let mut asm = Assembler::new();
            let mut stream_err = None;
            let mut first_content: Option<Instant> = None;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        // The request was billed even though we stopped listening.
                        self.record_settled(&asm, &sent, true, on_event);
                        // What the user already saw is kept, as plain text only: unsigned
                        // thinking and half-streamed tool calls cannot be sent back. The
                        // next prompt then follows an assistant message, as usual.
                        if let Some(text) = asm.partial_text() {
                            self.push(
                                messages,
                                Message::assistant(vec![ContentBlock::Text { text }]),
                            );
                        }
                        return Ok(cancelled);
                    }
                    next = stream.next() => next,
                };
                let Some(ev) = next else { break };
                match ev {
                    Ok(ev) => {
                        if first_content.is_none()
                            && matches!(
                                ev,
                                StreamEvent::TextDelta(_)
                                    | StreamEvent::ThinkingDelta(_)
                                    | StreamEvent::RedactedThinking(_)
                                    | StreamEvent::ToolUseStart { .. }
                            )
                        {
                            first_content = Some(Instant::now());
                        }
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
            let stream_ended = Instant::now();
            if let Some(e) = stream_err {
                // Tokens were still spent; account for them before failing.
                self.record_settled(&asm, &sent, true, on_event);
                return Err(e.into());
            }
            let (reported, saw_usage, chars) = (asm.usage(), asm.saw_usage(), asm.streamed_chars());
            let assembled = match asm.finish() {
                Ok(a) => a,
                Err(e) => {
                    // The stream ended without a stop reason, but tokens were billed.
                    self.settle_and_record(reported, saw_usage, chars, &sent, true, on_event);
                    return Err(e.into());
                }
            };
            self.settle_and_record(
                assembled.usage,
                assembled.saw_usage,
                assembled.streamed_chars,
                &sent,
                false,
                on_event,
            );
            if let Some(first) = first_content {
                on_event(AgentEvent::Timing(RequestTiming::new(
                    first.saturating_duration_since(sent_at),
                    stream_ended.saturating_duration_since(first),
                )));
            }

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
                self.push(messages, message);
            }

            match assembled.stop {
                StopReason::ToolUse if !assembled.calls.is_empty() => {
                    let ids: Vec<String> = assembled.calls.iter().map(|c| c.id.clone()).collect();
                    self.gate.observe_transcript(messages);
                    self.gate.note_budget(self.usage.budget_exceeded());
                    if let Some(screen) = &self.screen {
                        screen.note_budget(self.usage.budget_exceeded());
                    }
                    let cancel = self.cancel.clone();
                    let results = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            self.settle_gate(on_event, false);
                            self.settle_screen_unbilled(on_event);
                            // Every tool_use needs a result, or the conversation could
                            // not be continued.
                            let interrupted = ids.into_iter().map(|id| ContentBlock::ToolResult {
                                tool_use_id: id,
                                content: INTERRUPTED_RESULT.into(),
                                is_error: true,
                            }).collect();
                            self.push(messages, Message::user(interrupted));
                            return Ok(cancelled);
                        }
                        r = self.run_tools(assembled.calls, on_event) => r,
                    };
                    self.push(messages, Message::user(results));
                    if let Some(reason) = self.gate.halt_reason() {
                        return Ok(RunOutcome {
                            finish: FinishReason::Halted { reason },
                            iterations,
                        });
                    }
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

    fn record_settled(
        &mut self,
        asm: &Assembler,
        sent: &Sent,
        partial: bool,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        self.settle_and_record(
            asm.usage(),
            asm.saw_usage(),
            asm.streamed_chars(),
            sent,
            partial,
            on_event,
        );
    }

    /// Record a request's usage, falling back to an estimate where the server did not
    /// report it: no usage at all (cancelled, failed or truncated stream, or a server
    /// without usage support), or a partial request whose reported output (e.g. the
    /// placeholder in Anthropic's `message_start`) is below what was actually streamed.
    fn settle_and_record(
        &mut self,
        reported: TokenUsage,
        saw_usage: bool,
        chars: u64,
        sent: &Sent,
        partial: bool,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        let est_output = chars.div_ceil(CHARS_PER_TOKEN);
        let mut usage = reported;
        if !saw_usage {
            usage.input = sent.est_input;
            usage.output = est_output;
            usage.estimated = true;
        } else if partial && reported.output < est_output {
            usage.output = est_output;
            usage.estimated = true;
        }
        // Only a request that carried the conversation says how big it is.
        if !usage.estimated && sent.kind == RequestKind::Chat {
            self.last_reported = Some((usage.total_input(), sent.messages));
        }
        self.record(usage, sent.kind, on_event);
    }

    /// Estimated prompt tokens for `request`: the previous request's reported prompt
    /// plus the characters of the messages added since, else the whole request.
    fn estimate_input(&self, request: &ChatRequest) -> u64 {
        self.estimate_with(request, self.last_reported)
    }

    /// [`Self::estimate_input`] against a given earlier report (`None`: from scratch).
    fn estimate_with(&self, request: &ChatRequest, last: Option<(u64, usize)>) -> u64 {
        let chars = |m: &Message| serde_json::to_string(m).map_or(0, |s| s.chars().count() as u64);
        let (base, from) = match last {
            Some((prompt, n)) if n <= request.messages.len() => (prompt, n),
            _ => {
                let tools: usize = request
                    .tools
                    .iter()
                    .map(|t| t.name.len() + t.description.len() + t.input_schema.to_string().len())
                    .sum();
                (
                    (request.system.chars().count() as u64 + tools as u64)
                        .div_ceil(CHARS_PER_TOKEN),
                    0,
                )
            }
        };
        let delta: u64 = request.messages[from..].iter().map(chars).sum();
        base + delta.div_ceil(CHARS_PER_TOKEN)
    }

    fn record(
        &mut self,
        usage: TokenUsage,
        kind: RequestKind,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        let record = self
            .usage
            .record_kind(self.provider.name(), &self.config.model, usage, kind);
        on_event(AgentEvent::Request { record });
    }

    /// The request that carries `messages` as the conversation: what the next model
    /// call would send (before the provider adapts it to its wire format).
    pub fn request_for(&self, messages: &[Message]) -> ChatRequest {
        ChatRequest {
            model: self.config.model.clone(),
            system: self.config.system.clone(),
            messages: messages.to_vec(),
            tools: self.tools.specs(),
            max_tokens: self.config.max_tokens,
            hints: RequestHints::default(),
        }
    }

    /// The model's context window, when known.
    pub fn context_window(&self) -> Option<u64> {
        self.usage.pricing().context_window(&self.config.model)
    }

    /// Compact before the next request when the prompt it would carry has reached the
    /// configured share of the window. The size is the last reported prompt plus an
    /// estimate for what was added since. Returns true when the user cancelled.
    async fn maybe_compact(
        &mut self,
        messages: &mut Vec<Message>,
        auto: &mut AutoCompact,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> bool {
        if auto.awaiting_report && self.last_reported.is_some() {
            auto.awaiting_report = false;
        }
        if auto.awaiting_report {
            return false;
        }
        let used = self.estimate_input(&self.request_for(messages));
        if !should_compact(
            used,
            self.context_window(),
            self.config.compaction.auto_threshold_pct,
        ) {
            return false;
        }
        if let Some(failed_at) = self.auto_latch {
            let margin = self
                .context_window()
                .map_or(0.0, |w| w as f64 * AUTO_RETRY_GROWTH_PCT / 100.0);
            // A prompt that shrank is a different conversation (history was cleared or cut).
            if used >= failed_at && ((used - failed_at) as f64) < margin {
                return false;
            }
            self.auto_latch = None;
        }
        match self.compact(messages, None, true, on_event).await {
            Ok(_) => auto.awaiting_report = true,
            Err(CompactError::Cancelled) => return true,
            // The budget check right after this stops the run.
            Err(CompactError::BudgetExceeded) => {}
            Err(e) => {
                self.auto_latch = Some(used);
                if !matches!(e, CompactError::NothingToCompact | CompactError::NotSmaller) {
                    on_event(AgentEvent::CompactionFailed {
                        error: e.to_string(),
                    });
                }
            }
        }
        false
    }

    /// Replace the older part of `messages` with a summary written by the model.
    ///
    /// The summary is an ordinary request (same provider and model, no tools) recorded in
    /// the usage ledger as [`RequestKind::Compaction`], and it counts against the budget.
    /// Whatever goes wrong (an error, an empty or cut-off summary, cancellation) leaves
    /// `messages` as it was; the request is billed all the same.
    pub async fn compact(
        &mut self,
        messages: &mut Vec<Message>,
        focus: Option<&str>,
        automatic: bool,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<CompactionReport, CompactError> {
        if !automatic {
            self.auto_latch = None;
        }
        if self.usage.budget_exceeded() {
            return Err(CompactError::BudgetExceeded);
        }
        let plan = plan_compaction(messages, self.config.compaction.keep_turns)
            .ok_or(CompactError::NothingToCompact)?;
        let tokens_before = self.estimate_input(&self.request_for(messages));
        let request = summary_request(
            &self.config.model,
            &messages[..plan.head],
            focus,
            self.config.max_tokens,
            transcript_budget(self.context_window()),
        );
        let sent = Sent {
            est_input: self.estimate_with(&request, None),
            messages: request.messages.len(),
            kind: RequestKind::Compaction,
        };
        on_event(AgentEvent::CompactionStarted { automatic });
        let mut stream = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                self.settle_and_record(TokenUsage::default(), false, 0, &sent, true, on_event);
                return Err(CompactError::Cancelled);
            }
            r = self.provider.stream(request) => r?,
        };
        let mut asm = Assembler::new();
        loop {
            let next = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    self.record_settled(&asm, &sent, true, on_event);
                    return Err(CompactError::Cancelled);
                }
                next = stream.next() => next,
            };
            match next {
                None => break,
                Some(Ok(ev)) => asm.push(ev),
                Some(Err(e)) => {
                    self.record_settled(&asm, &sent, true, on_event);
                    return Err(e.into());
                }
            }
        }
        let (reported, saw_usage, chars) = (asm.usage(), asm.saw_usage(), asm.streamed_chars());
        let assembled = match asm.finish() {
            Ok(a) => a,
            Err(e) => {
                self.settle_and_record(reported, saw_usage, chars, &sent, true, on_event);
                return Err(e.into());
            }
        };
        self.settle_and_record(
            assembled.usage,
            assembled.saw_usage,
            assembled.streamed_chars,
            &sent,
            false,
            on_event,
        );
        match assembled.stop {
            StopReason::EndTurn | StopReason::StopSequence => {}
            StopReason::MaxTokens => return Err(CompactError::Truncated),
            StopReason::Refusal { category } => {
                return Err(CompactError::Declined(format!(
                    "refused (category: {})",
                    category.as_deref().unwrap_or("unspecified")
                )));
            }
            other => return Err(CompactError::Declined(format!("{other:?}"))),
        }
        let text = assembled.message.text();
        if text.trim().is_empty() {
            return Err(CompactError::EmptySummary);
        }
        let summary = summary_message_for(&text, &messages[..plan.head]);
        let after = apply_compaction(messages, plan.kept, summary.clone());
        // Both sides estimated the same way, or the comparison means nothing.
        let est_before = self.estimate_with(&self.request_for(messages), None);
        let est_after = self.estimate_with(&self.request_for(&after), None);
        if est_after >= est_before {
            return Err(CompactError::NotSmaller);
        }
        // The size the server last reported, less what the summary saves.
        let tokens_after = tokens_before.saturating_sub(est_before - est_after);
        let compaction = Compaction {
            summary,
            meta: CompactionMeta {
                kept: plan.kept,
                tokens_before,
                tokens_after,
                automatic,
            },
        };
        if let Some(sink) = &mut self.on_compaction {
            sink(&compaction);
        }
        *messages = after;
        self.auto_latch = None;
        // The report described the old conversation.
        self.last_reported = None;
        on_event(AgentEvent::Compacted {
            automatic,
            tokens_before,
            tokens_after,
            replaced: plan.head,
        });
        Ok(CompactionReport {
            tokens_before,
            tokens_after,
            replaced: plan.head,
            kept: plan.kept,
        })
    }

    /// Account for what the gate did on the way to its decisions: its model requests go
    /// into the usage tracker, and verdicts (when `show` is set) to the UI.
    fn settle_gate(&mut self, on_event: &mut (dyn FnMut(AgentEvent) + Send), show: bool) {
        for report in self.gate.take_reports() {
            match report {
                GateReport::Request {
                    provider,
                    model,
                    usage,
                } => {
                    let record =
                        self.usage
                            .record_kind(&provider, &model, usage, RequestKind::Classifier);
                    on_event(AgentEvent::Request { record });
                }
                GateReport::Verdict(v) if show => on_event(AgentEvent::Verdict(v)),
                GateReport::Verdict(_) => {}
            }
        }
    }

    /// Bill what a screen spent on screenings that were dropped half way.
    fn settle_screen_unbilled(&mut self, on_event: &mut (dyn FnMut(AgentEvent) + Send)) {
        let Some(screen) = self.screen.clone() else {
            return;
        };
        self.bill_screen(screen.take_unbilled(), on_event);
    }

    fn bill_screen(
        &mut self,
        requests: Vec<ScreenRequest>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        for ScreenRequest {
            provider,
            model,
            usage,
        } in requests
        {
            let record =
                self.usage
                    .record_kind(&provider, &model, usage, RequestKind::InjectionProbe);
            on_event(AgentEvent::Request { record });
        }
    }

    /// Run all calls concurrently; results come back in call order, all in one list.
    async fn run_tools(
        &mut self,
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
        self.gate.begin_turn();
        let futs = calls.iter().map(|c| self.run_one(c));
        let results = futures::future::join_all(futs).await;
        self.settle_gate(on_event, true);
        let mut blocks = Vec::with_capacity(calls.len());
        for (call, ran) in calls.into_iter().zip(results) {
            self.bill_screen(ran.requests, on_event);
            if let Some(finding) = ran.finding {
                on_event(AgentEvent::Injection {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    signals: finding.signals,
                    score: finding.score,
                    llm: finding.llm,
                });
            }
            on_event(AgentEvent::ToolResult {
                id: call.id.clone(),
                name: call.name,
                is_error: ran.is_error,
                content: ran.content.clone(),
            });
            blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id,
                content: ran.content,
                is_error: ran.is_error,
            });
        }
        blocks
    }

    async fn run_one(&self, call: &ToolCall) -> Ran {
        let input = match &call.input {
            Ok(v) => v.clone(),
            Err(e) => return Ran::plain(e.clone(), true),
        };
        let Some(tool) = self.tools.get(&call.name) else {
            return Ran::plain(format!("unknown tool `{}`", call.name), true);
        };
        if let Err(msg) = self.gate.authorize(&call.name, &input, &self.ctx).await {
            return Ran::plain(msg, true);
        }
        let ctx = self
            .ctx
            .clone()
            .with_path_filter(self.gate.path_filter(&call.name));
        let (content, is_error) = match tool.call(input, &ctx).await {
            Ok(out) => (out.content, false),
            Err(e) => (e.to_string(), true),
        };
        // an error message may quote what it choked on, so only a success is the harness's own
        let trust = if is_error {
            OutputTrust::Untrusted
        } else {
            tool.output_trust()
        };
        let Some(screen) = self.screen.as_ref() else {
            return Ran::plain(content, is_error);
        };
        let screened = if screen.applies(&call.name, trust) {
            screen.screen(&call.name, &content, &self.ctx.cancel).await
        } else {
            Screened::default()
        };
        // Text that imitates the notice is escaped in every result, screened or not, flagged
        // or not, so that the notice is the one thing in a result that only we can write.
        let (content, escaped) = escape_notice_markers(&content);
        let content = match &screened.finding {
            Some(f) => append_notice(&content, &call.name, f, escaped),
            None if escaped > 0 => append_escape_note(&content, escaped),
            None => content,
        };
        Ran {
            content,
            is_error,
            finding: screened.finding,
            requests: screened.requests,
        }
    }
}

/// What running one call came to.
struct Ran {
    content: String,
    is_error: bool,
    /// Set when the content got a notice.
    finding: Option<Finding>,
    /// Model requests the screen made.
    requests: Vec<ScreenRequest>,
}

impl Ran {
    fn plain(content: String, is_error: bool) -> Ran {
        Ran {
            content,
            is_error,
            finding: None,
            requests: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_rate_needs_a_real_window_and_tokens() {
        let t = |stream_ms| {
            RequestTiming::new(Duration::from_millis(900), Duration::from_millis(stream_ms))
        };
        assert_eq!(t(900).ttft_ms, 900);
        for (stream_ms, tokens, want) in [
            (2000, 100, Some(50.0)),
            (250, 10, Some(40.0)),
            (249, 10, None),
            (2000, 0, None),
        ] {
            assert_eq!(
                t(stream_ms).tokens_per_sec(tokens),
                want,
                "{stream_ms}ms {tokens}"
            );
        }
    }

    #[test]
    fn finish_notice_table() {
        for (finish, want) in [
            (FinishReason::EndTurn, None),
            (
                FinishReason::Refusal {
                    category: Some("cyber".into()),
                },
                Some("category: cyber"),
            ),
            (
                FinishReason::Refusal { category: None },
                Some("unspecified"),
            ),
            (FinishReason::BudgetExceeded, Some("budget")),
            (FinishReason::MaxIterations, Some("iterations")),
            (FinishReason::MaxTokens, Some("token limit")),
            (FinishReason::Cancelled, Some("interrupted")),
        ] {
            let got = finish.notice();
            match want {
                None => assert!(got.is_none()),
                Some(w) => assert!(got.unwrap().contains(w), "{finish:?}"),
            }
        }
    }
}
