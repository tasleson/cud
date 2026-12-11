//! The numbers and labels of the status bar. Pure: no terminal involved.
//!
//! The `~` marker follows the same rules as the report printed after `codeforme run`:
//! token counts and cost carry it when any request of the session was estimated, today's
//! total when it contains estimates, and the context figure when the last request was one.

use codeforme_core::{RequestTiming, plural};
use codeforme_usage::{
    ContextUsage, Cost, ModelTotals, PricingTable, RequestRecord, TokenUsage, Totals, cost_label,
    count, count_est, duration_label, today_label,
};
use std::time::Duration;

/// What the current or latest turn did, for the timing figures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TurnStats {
    /// Chat requests that finished (summary and classifier requests are not counted).
    requests: u64,
    tool_calls: u64,
    /// Wall-clock time of the whole turn; set when it ends.
    elapsed: Option<Duration>,
}

/// Everything the status bar shows.
#[derive(Debug, Clone)]
pub struct Status {
    pub provider: String,
    pub model: String,
    pub effort: String,
    /// This session's requests since the program started.
    pub run: ModelTotals,
    /// Today's total over all sessions; `None` without a ledger.
    pub today: Option<Totals>,
    pub budget: Option<Cost>,
    /// Spend that counts against the budget but is not in `run`: what a resumed session
    /// had cost before, and the sessions this process ran before a `/clear`.
    carried: Cost,
    /// Usage of the latest request and the context window of the model it went to, for the
    /// context meter. The window is kept with the request: after `/model` the figure
    /// still describes what was sent, to the model that got it.
    last_request: Option<(TokenUsage, Option<u64>)>,
    pricing: PricingTable,
    turn: TurnStats,
    /// Timing of the latest request that ran to the end of its stream in this turn, with
    /// the output tokens the server reported for it (`None` when they were estimated).
    last_timing: Option<(RequestTiming, Option<u64>)>,
    /// Output tokens the server reported for the latest chat request.
    last_reported_output: Option<u64>,
    /// Auto permission mode is on: a classifier decides the calls that would ask.
    pub auto: bool,
}

/// How a figure should be drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Normal,
    Warning,
}

impl Status {
    pub fn new(
        provider: &str,
        model: &str,
        effort: &str,
        pricing: PricingTable,
        budget: Option<Cost>,
        today: Option<Totals>,
    ) -> Status {
        Status {
            provider: provider.into(),
            model: model.into(),
            effort: effort.into(),
            run: ModelTotals::default(),
            today,
            budget,
            carried: Cost::ZERO,
            last_request: None,
            pricing,
            turn: TurnStats::default(),
            last_timing: None,
            last_reported_output: None,
            auto: false,
        }
    }

    pub fn with_auto(mut self, auto: bool) -> Status {
        self.auto = auto;
        self
    }

    /// `auto` while the classifier decides permission questions.
    pub fn auto_text(&self) -> Option<&'static str> {
        self.auto.then_some("auto")
    }

    /// Count `spend` already made (by a session being resumed) against the budget.
    pub fn with_carried(mut self, spend: Cost) -> Status {
        self.carried = spend;
        self
    }

    /// Everything that counts against the budget so far.
    pub fn carried(&self) -> Cost {
        self.carried
    }

    pub fn pricing(&self) -> &PricingTable {
        &self.pricing
    }

    /// Account for a finished model request.
    pub fn record(&mut self, r: &RequestRecord) {
        let measures_context = r.kind.is_chat();
        self.run.add(&r.usage, r.cost);
        if let Some(t) = &mut self.today {
            t.requests += 1;
            t.usage += r.usage;
            match r.cost {
                Some(c) => t.cost += c,
                None => t.unpriced_requests += 1,
            }
        }
        // A summary request carries the old conversation, not the one that goes on.
        if measures_context {
            self.turn.requests += 1;
            self.last_reported_output = (!r.usage.estimated).then_some(r.usage.output);
            self.last_request = Some((r.usage, self.pricing.context_window(&r.model)));
        }
    }

    /// A turn starts: its figures begin again, and the previous turn's are dropped.
    pub fn turn_started(&mut self) {
        self.turn = TurnStats::default();
        self.last_timing = None;
    }

    /// The turn took `elapsed` from submit to the end.
    pub fn turn_finished(&mut self, elapsed: Duration) {
        self.turn.elapsed = Some(elapsed);
    }

    pub fn tool_called(&mut self) {
        self.turn.tool_calls += 1;
    }

    /// The timing of the request whose usage was recorded just before.
    pub fn record_timing(&mut self, t: RequestTiming) {
        self.last_timing = Some((t, self.last_reported_output));
    }

    /// `ttft 850ms, 42 tok/s` for the latest request of the turn. The rate is left out
    /// unless the server reported the output tokens and the window was long enough.
    pub fn request_timing_text(&self) -> Option<String> {
        let (t, output) = self.last_timing?;
        let mut text = format!("ttft {}", duration_label(t.ttft()));
        if let Some(rate) = output.and_then(|n| t.tokens_per_sec(n)) {
            text.push_str(&format!(", {} tok/s", rate_label(rate)));
        }
        Some(text)
    }

    /// `turn 12.3s (2 req, 3 tools)` once the turn has ended (just `turn 12.3s` when it made no
    /// request and called no tool, as a compaction does); `None` before that, while
    /// the status bar shows the running clock instead.
    pub fn turn_text(&self) -> Option<String> {
        let elapsed = self.turn.elapsed?;
        let TurnStats {
            requests,
            tool_calls,
            ..
        } = self.turn;
        let time = duration_label(elapsed);
        if requests == 0 && tool_calls == 0 {
            // a compaction, or a review with nothing to review
            return Some(format!("turn {time}"));
        }
        Some(format!(
            "turn {time} ({requests} req, {tool_calls} tool{})",
            plural(tool_calls as usize)
        ))
    }

    /// The conversation was compacted: the prompt is now about `tokens` (an estimate, until
    /// the next request reports the real size).
    pub fn compacted(&mut self, tokens: u64) {
        let window = self.pricing.context_window(&self.model);
        let usage = TokenUsage {
            input: tokens,
            estimated: true,
            ..Default::default()
        };
        self.last_request = Some((usage, window));
    }

    /// Start counting a fresh session (`/clear`); today's total keeps running. What was
    /// spent stays counted against the budget.
    pub fn reset_session(&mut self) {
        self.carried = Cost(self.carried.0.saturating_add(self.run.cost.0));
        self.run = ModelTotals::default();
        self.last_request = None;
        self.turn_started();
    }

    /// The last request's prompt size against the window of the model that served it.
    pub fn context(&self) -> Option<ContextUsage> {
        let (usage, window) = self.last_request?;
        Some(ContextUsage::from_request(&usage, window))
    }

    /// `anthropic/claude-opus-5-5 | high`
    pub fn model_text(&self) -> String {
        format!("{}/{} | {}", self.provider, self.model, self.effort)
    }

    /// `in 100 | cw 0 | cr 900 | out 5 | hit 90.0%`; `cr ~900 | hit ~90.0%` when the
    /// server reported no cache reads and a prefix-reuse estimate exists.
    pub fn tokens_text(&self) -> String {
        let u = &self.run.usage;
        let (cr, hit) = match u.approx_cache_hit_pct() {
            Some(pct) => (count_est(u.cache_read_est, true), format!("~{pct:.1}%")),
            None => (count(u.cache_read), format!("{:.1}%", u.cache_hit_pct())),
        };
        format!(
            "in {} | cw {} | cr {cr} | out {} | hit {hit}",
            count_est(u.input, u.estimated),
            count(u.cache_write()),
            count_est(u.output, u.estimated),
        )
    }

    /// `$0.0015`, `~$0.0015`, or `unknown` when nothing could be priced.
    pub fn cost_text(&self) -> String {
        cost_label(
            self.run.cost,
            self.run.unpriced_requests,
            self.run.requests,
            self.run.usage.estimated,
        )
    }

    pub fn today_text(&self) -> Option<String> {
        self.today.as_ref().map(today_label)
    }

    /// `ctx 1,000/1,000,000 0%` (or just the tokens when the window is unknown), and
    /// whether to warn. `None` before the first request.
    pub fn context_text(&self) -> Option<(String, Level)> {
        let c = self.context()?;
        let tilde = if c.estimated { "~" } else { "" };
        let text = match (c.window, c.pct()) {
            (Some(w), Some(p)) => format!("ctx {tilde}{}/{} {p:.0}%", count(c.used), count(w)),
            _ => format!("ctx {tilde}{}", count(c.used)),
        };
        let level = if c.is_warning() {
            Level::Warning
        } else {
            Level::Normal
        };
        Some((text, level))
    }

    /// The budget still available; `None` when no budget is set.
    pub fn budget_text(&self) -> Option<String> {
        let b = self.budget?;
        if self.run.requests > 0 && self.run.unpriced_requests >= self.run.requests {
            return Some("budget unenforced: no price for this model".into());
        }
        let spent = self.carried.0.saturating_add(self.run.cost.0);
        let left = Cost(b.0.saturating_sub(spent));
        let tilde = if self.run.usage.estimated { "~" } else { "" };
        Some(format!("budget {tilde}{left} left"))
    }
}

/// Tokens per second to two significant figures at most: `8.3`, `42`, `1,200`.
fn rate_label(rate: f64) -> String {
    if rate < 10.0 {
        format!("{rate:.1}")
    } else {
        count(rate.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPUS: &str = "claude-opus-5-5";

    fn status(model: &str, budget: Option<f64>) -> Status {
        Status::new(
            "anthropic",
            model,
            "high",
            PricingTable::builtin(),
            budget.map(Cost::from_usd),
            Some(Totals::default()),
        )
    }

    fn record(model: &str, usage: TokenUsage, status: &Status) -> RequestRecord {
        RequestRecord {
            provider: "anthropic".into(),
            model: model.into(),
            usage,
            cost: status.pricing().cost(model, &usage),
            kind: Default::default(),
        }
    }

    fn usage(input: u64, write: u64, read: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input,
            cache_write_5m: write,
            cache_read: read,
            output,
            ..Default::default()
        }
    }

    #[test]
    fn compaction_requests_leave_the_context_figure_alone_until_the_result_is_known() {
        let mut s = status(OPUS, None);
        let chat = record(OPUS, usage(900_000, 0, 0, 5), &s);
        s.record(&chat);
        assert_eq!(s.context_text().unwrap().0, "ctx 900,000/1,000,000 90%");
        assert_eq!(s.context_text().unwrap().1, Level::Warning);
        // the summary request is billed and counted, but is not the conversation's size
        let mut summary = record(OPUS, usage(950_000, 0, 0, 800), &s);
        summary.kind = codeforme_usage::RequestKind::Compaction;
        s.record(&summary);
        assert_eq!(s.run.requests, 2);
        assert_eq!(s.context_text().unwrap().0, "ctx 900,000/1,000,000 90%");
        // the compacted size replaces it, marked as an estimate, and clears the warning
        s.compacted(12_000);
        let (text, level) = s.context_text().unwrap();
        assert_eq!(
            (text.as_str(), level),
            ("ctx ~12,000/1,000,000 1%", Level::Normal)
        );
    }

    fn timing(ttft_ms: u64, stream_ms: u64) -> RequestTiming {
        RequestTiming::new(
            Duration::from_millis(ttft_ms),
            Duration::from_millis(stream_ms),
        )
    }

    #[test]
    fn request_timing_text_table() {
        // (ttft, stream, usage of the request, wanted text)
        let exact = usage(10, 0, 0, 84);
        let estimated = TokenUsage {
            estimated: true,
            ..exact
        };
        for (ttft, stream, u, want) in [
            (850, 2000, exact, Some("ttft 850ms, 42 tok/s")),
            (1200, 20_000, exact, Some("ttft 1.2s, 4.2 tok/s")),
            (1200, 100, exact, Some("ttft 1.2s")),
            (1200, 2000, estimated, Some("ttft 1.2s")),
            (1200, 2000, usage(10, 0, 0, 0), Some("ttft 1.2s")),
        ] {
            let mut s = status(OPUS, None);
            s.turn_started();
            assert_eq!(s.request_timing_text(), None);
            let r = record(OPUS, u, &s);
            s.record(&r);
            s.record_timing(timing(ttft, stream));
            assert_eq!(s.request_timing_text().as_deref(), want, "{ttft} {stream}");
        }
    }

    #[test]
    fn turn_figures_count_chat_requests_and_tool_calls_and_restart_each_turn() {
        let mut s = status(OPUS, None);
        s.turn_started();
        assert_eq!(s.turn_text(), None);
        for _ in 0..2 {
            let r = record(OPUS, usage(1, 0, 0, 1), &s);
            s.record(&r);
        }
        // a summary request is not a model request of the conversation
        let mut summary = record(OPUS, usage(1, 0, 0, 1), &s);
        summary.kind = codeforme_usage::RequestKind::Compaction;
        s.record(&summary);
        s.tool_called();
        s.record_timing(timing(500, 1000));
        // while the turn runs only the clock (kept by the app) is shown
        assert_eq!(s.turn_text(), None);
        s.turn_finished(Duration::from_millis(125_000));
        assert_eq!(s.turn_text().as_deref(), Some("turn 2m05s (2 req, 1 tool)"));
        s.turn_started();
        assert_eq!((s.turn_text(), s.request_timing_text()), (None, None));
        s.turn_finished(Duration::from_millis(850));
        assert_eq!(s.turn_text().as_deref(), Some("turn 850ms"));
    }

    #[test]
    fn the_auto_indicator_follows_the_mode() {
        let s = status(OPUS, None);
        assert_eq!(s.auto_text(), None);
        assert_eq!(s.with_auto(true).auto_text(), Some("auto"));
    }

    #[test]
    fn labels_before_any_request() {
        let s = status(OPUS, None);
        assert_eq!(s.model_text(), "anthropic/claude-opus-5-5 | high");
        assert_eq!(s.tokens_text(), "in 0 | cw 0 | cr 0 | out 0 | hit 0.0%");
        assert_eq!(s.cost_text(), "$0.0000");
        assert_eq!(s.today_text().as_deref(), Some("$0.0000"));
        assert_eq!(s.context_text(), None);
        assert_eq!(s.budget_text(), None);
    }

    #[test]
    fn tokens_text_marks_estimated_cache_reads() {
        let mut s = status(OPUS, None);
        let u = TokenUsage {
            cache_read_est: 800,
            ..usage(1000, 0, 0, 5)
        };
        let r = record(OPUS, u, &s);
        s.record(&r);
        assert_eq!(
            s.tokens_text(),
            "in 1,000 | cw 0 | cr ~800 | out 5 | hit ~80.0%"
        );
        // exact cache data wins over an estimate
        let mut s = status(OPUS, None);
        let u = TokenUsage {
            cache_read_est: 800,
            ..usage(100, 0, 900, 5)
        };
        let r = record(OPUS, u, &s);
        s.record(&r);
        assert_eq!(
            s.tokens_text(),
            "in 100 | cw 0 | cr 900 | out 5 | hit 90.0%"
        );
    }

    #[test]
    fn tokens_cost_context_and_budget_after_requests() {
        let mut s = status(OPUS, Some(1.0));
        let r = record(OPUS, usage(100, 0, 900, 5), &s);
        s.record(&r);
        // 100 * $4/MTok + 900 * $0.20/MTok + 5 * $20/MTok = $0.00068
        assert_eq!(
            s.tokens_text(),
            "in 100 | cw 0 | cr 900 | out 5 | hit 90.0%"
        );
        assert_eq!(s.cost_text(), "$0.00068");
        assert_eq!(s.budget_text().as_deref(), Some("budget $0.99932 left"));
        assert_eq!(
            s.context_text(),
            Some(("ctx 1,000/1,000,000 0%".into(), Level::Normal))
        );
        // today keeps accumulating on top of what was already there
        assert_eq!(s.today_text().as_deref(), Some("$0.00068"));
        // a second request: the context shows the latest request only
        let r = record(OPUS, usage(10, 20, 30, 1), &s);
        s.record(&r);
        assert_eq!(s.context_text().unwrap().0, "ctx 60/1,000,000 0%");
        assert_eq!(s.run.requests, 2);
    }

    #[test]
    fn context_warns_above_eighty_percent_and_follows_the_model() {
        let mut s = status(OPUS, None);
        for (used, level) in [(800_000, Level::Normal), (800_001, Level::Warning)] {
            let r = record(OPUS, usage(0, 0, used, 0), &s);
            s.record(&r);
            let (text, got) = s.context_text().unwrap();
            assert_eq!(got, level, "{text}");
        }
        assert_eq!(s.context_text().unwrap().0, "ctx 800,001/1,000,000 80%");
        // after /model the figure still describes the request that was made, against the
        // window of the model that served it, until the next request
        s.model = "qwen3-coder".into();
        assert_eq!(s.context_text().unwrap().0, "ctx 800,001/1,000,000 80%");
        // a model without a known window shows tokens only, and never warns
        let r = record("qwen3-coder", usage(0, 0, 900_000, 0), &s);
        s.record(&r);
        assert_eq!(
            s.context_text(),
            Some(("ctx 900,000".into(), Level::Normal))
        );
        // and a configured window turns the meter on again
        let mut table = PricingTable::builtin();
        table.extend_context_windows([("qwen3-coder".to_string(), 1_000_000)]);
        s.pricing = table;
        s.record(&r);
        assert_eq!(s.context_text().unwrap().1, Level::Warning);
        // a small-window model followed by a big one: each figure uses its own window
        table = PricingTable::builtin();
        table.extend_context_windows([("tiny".to_string(), 1_000)]);
        s.pricing = table;
        let r = record("tiny", usage(0, 0, 900, 0), &s);
        s.record(&r);
        s.model = OPUS.into();
        assert_eq!(s.context_text().unwrap().0, "ctx 900/1,000 90%");
    }

    #[test]
    fn tilde_marks_estimates_the_way_the_run_report_does() {
        let mut s = status(OPUS, Some(1.0));
        let est = TokenUsage {
            estimated: true,
            ..usage(7, 0, 0, 3)
        };
        let r = record(OPUS, est, &s);
        s.record(&r);
        assert!(s.tokens_text().starts_with("in ~7 "), "{}", s.tokens_text());
        assert!(s.tokens_text().contains("out ~3"));
        assert!(s.cost_text().starts_with("~$"), "{}", s.cost_text());
        assert!(s.today_text().unwrap().starts_with("~$"));
        assert_eq!(s.context_text().unwrap().0, "ctx ~7/1,000,000 0%");
        assert!(s.budget_text().unwrap().starts_with("budget ~$"));
        // an exact session next to an estimated day: only today carries the `~`
        let mut s = status(OPUS, None);
        s.today = Some(Totals {
            requests: 1,
            usage: est,
            cost: Cost(5),
            unpriced_requests: 0,
        });
        let r = record(OPUS, usage(1, 0, 0, 1), &s);
        s.record(&r);
        assert!(!s.cost_text().contains('~'));
        assert!(s.today_text().unwrap().starts_with('~'));
    }

    #[test]
    fn unpriced_models_are_unknown_and_cannot_be_budgeted() {
        let mut s = status("mystery", Some(2.0));
        let r = record("mystery", usage(5, 0, 0, 5), &s);
        s.record(&r);
        assert_eq!(s.cost_text(), "unknown");
        assert_eq!(s.today_text().as_deref(), Some("unknown"));
        assert!(s.budget_text().unwrap().contains("unenforced"));
        // without a ledger there is no today figure
        s.today = None;
        assert_eq!(s.today_text(), None);
        // `/clear` starts over for the session only
        s.reset_session();
        assert_eq!(s.run.requests, 0);
        assert_eq!(s.context_text(), None);
    }

    #[test]
    fn a_resumed_session_starts_with_its_earlier_spend() {
        let mut s = status(OPUS, Some(1.0)).with_carried(Cost::from_usd(0.75));
        assert_eq!(s.budget_text().as_deref(), Some("budget $0.2500 left"));
        // the run figures are only this process's
        assert_eq!(s.cost_text(), "$0.0000");
        // 5,000 output tokens on opus at $20/MTok is $0.10
        let r = record(OPUS, usage(0, 0, 0, 5_000), &s);
        s.record(&r);
        assert_eq!(s.budget_text().as_deref(), Some("budget $0.1500 left"));
        s.reset_session();
        assert_eq!(s.budget_text().as_deref(), Some("budget $0.1500 left"));
    }

    #[test]
    fn budget_never_goes_negative() {
        let mut s = status(OPUS, Some(0.0001));
        let r = record(OPUS, usage(0, 0, 0, 1_000_000), &s);
        s.record(&r);
        assert_eq!(s.budget_text().as_deref(), Some("budget $0.0000 left"));
    }
}
