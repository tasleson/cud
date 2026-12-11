//! `codeforme chat`: the interactive TUI. This file is the I/O loop; what things mean is
//! decided by `codeforme_tui::app::App`, and how they look by `codeforme_tui::render`.

use crate::ChatArgs;
use crate::config::Config;
use crate::report::run_summary;
use crate::review::{Prepared as ReviewPrepared, prepare_here};
use crate::run::signal_exit_code;
use crate::sessions_cmd::{DEFAULT_SESSION_LIMIT, format_plan, format_sessions, open_store};
use crate::setup::{
    Prepared, Requested, Resume, Session, SessionOptions, choose, prepare, system_prompt,
};
use crate::terminal::{Terminal, TerminalGuard, restore};
use crate::usage_cmd::usage_text;
use anyhow::{Result, bail};
use codeforme_core::{
    CancellationToken, ChatRequest, CompactError, FinishReason, Message, RequestHints, plural,
};
use codeforme_perm::{LintAccess, Mode};
use codeforme_providers::anthropic::Effort;
use codeforme_tui::app::{App, Effect, Event, Notice, NoticeLevel, UndoPreview};
use codeforme_tui::context_view::ContextView;
use codeforme_tui::prompter::{Emit, Replies, TuiPrompter};
use codeforme_tui::ratatui::crossterm::event::{self, Event as TermEvent};
use codeforme_tui::render;
use codeforme_tui::status::Status;
use codeforme_usage::{Cost, Ledger};
use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// How often the spinner advances.
const TICK: Duration = Duration::from_millis(100);
/// How a session whose first turn is a review is listed.
const REVIEW_LISTING: &str = "(review)";
/// Said by `/compact` when there is no conversation yet.
const NOTHING_TO_COMPACT: &str = "nothing to compact yet: the conversation is empty";
/// How long quitting waits for a cancelled turn to record its usage.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// Everything the loop reacts to.
enum Msg {
    Ui(Event),
    TurnDone {
        session: Box<Session>,
        result: Result<FinishReason, String>,
    },
    /// The turn's task died without reporting back.
    TurnLost(String),
    /// A signal (its number) asked the process to end.
    Terminated(i32),
    /// A thread the UI cannot work without died; the text says what.
    Fatal(String),
    /// What looking at the change for `/review` number `seq` found.
    ReviewPrepared {
        seq: u64,
        result: Result<ReviewPrepared, String>,
    },
}

enum Slot {
    /// Chosen but not started: nothing is written until the first prompt.
    Prepared(Box<Prepared>),
    Ready(Box<Session>),
    Running,
    /// Nothing usable (a start failed); the next prompt starts a new session.
    Empty,
}

/// `/context` before anything was sent in a new session.
const NO_CONTEXT_YET: &str =
    "the context is available once the first prompt of this session has been sent";
/// `/context` on a resumed session that has not been prompted yet.
const RESUMED_CONTEXT_NOTE: &str =
    "Resumed session, not started yet: the tool list is shown once the first prompt is sent.";

/// The `/context` view of a resumed session that is not open yet; `None` when it has no
/// messages (nothing would show but the system prompt).
fn resumed_context(model: &str, messages: &[Message]) -> Option<ContextView> {
    (!messages.is_empty()).then(|| ContextView {
        request: ChatRequest {
            model: model.to_string(),
            system: system_prompt(),
            messages: messages.to_vec(),
            tools: Vec::new(),
            max_tokens: None,
            hints: RequestHints::default(),
        },
        note: Some(RESUMED_CONTEXT_NOTE.into()),
        tools_known: false,
    })
}

struct Chat {
    config: Config,
    requested: Requested,
    options: SessionOptions,
    slot: Slot,
    tx: UnboundedSender<Msg>,
    cancel: Option<CancellationToken>,
    /// The session the running turn belongs to, to reopen it if the turn dies.
    running_session: Option<String>,
    replies: Arc<Replies>,
    /// What the process exits with: 0, or 128 plus the signal that ended it.
    exit_code: u8,
    /// Why the session ended against the user's wishes, to report once the terminal is back.
    fatal: Option<String>,
    /// Number of the last `/review`, so that a late answer to a cancelled one is ignored.
    review_seq: u64,
    /// Whether that `/review` is still looking at the change (no turn runs yet).
    review_pending: bool,
}

/// Run `prepare` off the UI loop and send its result as [`Msg::ReviewPrepared`] number `seq`.
fn spawn_review_prep(
    tx: &UnboundedSender<Msg>,
    seq: u64,
    prepare: impl FnOnce() -> Result<ReviewPrepared, String> + Send + 'static,
) {
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(prepare)
            .await
            .unwrap_or_else(|e| Err(format!("looking at the change failed: {e}")));
        let _ = tx.send(Msg::ReviewPrepared { seq, result });
    });
}

pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn session_status_line(session: &Session) -> String {
    let today = session.ledger.as_ref().and_then(|l| l.today_total().ok());
    format!(
        "session {} ({} message{})\n{}\nresume with `codeforme chat --resume {}`",
        session.id,
        session.messages.len(),
        plural(session.messages.len()),
        run_summary(session.agent.usage().total(), today.as_ref()),
        session.id
    )
}

pub async fn chat(config: Config, args: ChatArgs) -> Result<ExitCode> {
    if !is_interactive() {
        bail!(
            "codeforme chat needs an interactive terminal; for scripts use `codeforme run -p \"<prompt>\"`"
        );
    }
    #[cfg_attr(not(feature = "test-support"), allow(unused_mut))]
    let mut requested = Requested {
        provider: args.provider.clone(),
        model: args.model.clone(),
        effort: args.effort,
        provider_override: None,
    };
    #[cfg(feature = "test-support")]
    if let Some(script) = &args.mock_script {
        requested.provider_override = Some(crate::mock_script::load(script)?);
    }
    let resume = Resume::from_flags(args.continue_latest, args.resume.as_deref());
    let mut prepared = prepare(&config, &requested, &resume)?;

    let mode = if args.yes {
        Mode::AutoYes
    } else if args.read_only {
        Mode::ReadOnly
    } else {
        Mode::Normal
    };
    let auto = crate::auto::wanted(&config, args.auto);
    crate::auto::check_mode(auto, mode)?;
    let (tx, rx) = unbounded_channel::<Msg>();
    // Everything that wants the user's attention goes through the event channel, never to
    // stderr: the screen belongs to the TUI.
    let emit: Emit = {
        let tx = tx.clone();
        Arc::new(move |event| {
            let _ = tx.send(Msg::Ui(event));
        })
    };
    let prompter = Arc::new(TuiPrompter::new(emit.clone()));
    let replies = prompter.replies();
    let options = SessionOptions {
        budget: args.budget,
        carried_spend: Cost::ZERO,
        max_tokens: args.max_tokens,
        mode,
        prompter,
        notices: Some(Arc::new(move |text: &str| {
            emit(Event::Notice(Notice::new(NoticeLevel::Warning, text)));
        })),
        fast_path_notices: None,
        auto,
    };

    let workspace = std::env::current_dir()?;
    let budget = options.budget.or(config.budget_usd).map(Cost::from_usd);
    let today = Ledger::default_location().and_then(|l| l.today_total().ok());
    let choice = &prepared.choice;
    let status = Status::new(
        &choice.provider_name,
        &choice.model,
        choice.effort.as_str(),
        config.pricing_table(),
        budget,
        today,
    )
    .with_auto(auto)
    .with_carried(Cost(
        prepared
            .previous
            .as_ref()
            .and_then(|(m, _)| m.spent_pico)
            .unwrap_or(0),
    ));
    let mut app = App::new(status, workspace);
    for w in std::mem::take(&mut prepared.warnings) {
        app.push_notice(NoticeLevel::Warning, w);
    }
    if let Some((meta, messages)) = &prepared.previous {
        app.load_history(messages);
        app.push_notice(
            NoticeLevel::Info,
            format!(
                "resumed session {} ({} message{})",
                meta.id,
                messages.len(),
                plural(messages.len())
            ),
        );
    }

    let mut chat = Chat {
        config,
        requested,
        options,
        slot: Slot::Prepared(Box::new(prepared)),
        tx: tx.clone(),
        cancel: None,
        running_session: None,
        replies,
        exit_code: 0,
        fatal: None,
        review_seq: 0,
        review_pending: false,
    };
    let signals = SignalWatcher::register()?;
    let (guard, mut terminal) = TerminalGuard::enter()?;
    spawn_input_thread(tx.clone());
    spawn_ticker(tx.clone());
    signals.spawn(tx);
    let last = chat.run_loop(&mut terminal, &mut app, rx).await;
    drop(terminal);
    drop(guard);
    chat.shutdown_servers().await;
    // The terminal is back to normal: now it is fine to print.
    if let Some(line) = last? {
        eprintln!("{line}");
    }
    if let Some(why) = chat.fatal {
        bail!(why);
    }
    Ok(ExitCode::from(chat.exit_code))
}

/// Tells the loop to end the session when the thread or task holding it dies by panic, so
/// the UI never stays up without its input or its clock.
struct DeathNotice {
    tx: UnboundedSender<Msg>,
    what: &'static str,
}

impl Drop for DeathNotice {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.tx.send(Msg::Fatal(format!(
                "the {} stopped unexpectedly",
                self.what
            )));
        }
    }
}

fn spawn_input_thread(tx: UnboundedSender<Msg>) {
    // Blocking reads on their own thread; it ends with the process.
    std::thread::spawn(move || {
        let _notice = DeathNotice {
            tx: tx.clone(),
            what: "keyboard input thread",
        };
        loop {
            let ev = match event::read() {
                Ok(TermEvent::Key(k)) => Event::Key(k),
                Ok(TermEvent::Mouse(m)) => Event::Mouse(m),
                Ok(TermEvent::Paste(p)) => Event::Paste(p),
                Ok(TermEvent::Resize(w, h)) => Event::Resize(w, h),
                Ok(_) => continue,
                Err(e) => {
                    let _ = tx.send(Msg::Fatal(format!("cannot read the terminal: {e}")));
                    break;
                }
            };
            if tx.send(Msg::Ui(ev)).is_err() {
                break;
            }
        }
    });
}

fn spawn_ticker(tx: UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let _notice = DeathNotice {
            tx: tx.clone(),
            what: "ticker",
        };
        let mut interval = tokio::time::interval(TICK);
        loop {
            interval.tick().await;
            if tx.send(Msg::Ui(Event::Tick)).is_err() {
                break;
            }
        }
    });
}

/// Signals that end the session cleanly, which also puts the terminal back. SIGINT and
/// SIGQUIT only arrive from outside (`kill`): Ctrl-C and Ctrl-\\ are plain keys in raw mode.
/// The first one asks the loop to quit; a second one exits at once, for a loop that is stuck.
struct SignalWatcher {
    streams: Vec<(i32, tokio::signal::unix::Signal)>,
}

/// Remembers that a signal was already seen.
#[derive(Default)]
struct Escalation(AtomicBool);

impl Escalation {
    /// Whether this is a repeat, which must end the process without waiting.
    fn is_repeat(&self) -> bool {
        self.0.swap(true, Ordering::SeqCst)
    }
}

impl SignalWatcher {
    /// Take over the signals. Done before the terminal goes raw, so there is no moment in
    /// which a signal would kill the process with the terminal still switched.
    fn register() -> Result<SignalWatcher> {
        use tokio::signal::unix::{SignalKind, signal};
        let streams = [
            SignalKind::terminate(),
            SignalKind::hangup(),
            SignalKind::interrupt(),
            SignalKind::quit(),
        ]
        .into_iter()
        .map(|kind| Ok((kind.as_raw_value(), signal(kind)?)))
        .collect::<std::io::Result<_>>()?;
        Ok(SignalWatcher { streams })
    }

    fn spawn(self, tx: UnboundedSender<Msg>) {
        let escalation = Arc::new(Escalation::default());
        for (number, mut stream) in self.streams {
            let (tx, escalation) = (tx.clone(), escalation.clone());
            tokio::spawn(async move {
                let _notice = DeathNotice {
                    tx: tx.clone(),
                    what: "signal handler",
                };
                while stream.recv().await.is_some() {
                    if escalation.is_repeat() {
                        restore();
                        // exiting runs no destructors, which would kill the language servers
                        codeforme_tools::kill_language_servers();
                        std::process::exit(i32::from(signal_exit_code(number)));
                    }
                    let _ = tx.send(Msg::Terminated(number));
                }
            });
        }
    }
}

/// What a `/provider`, `/model` or `/effort` switch changed, for [`switch_warnings`].
struct SwitchFacts<'a> {
    /// (provider, model, effort) in use before and after.
    before: (&'a str, &'a str, &'a str),
    after: (&'a str, &'a str, &'a str),
    effort_asked: bool,
    /// The new provider acts on the effort setting.
    uses_effort: bool,
    /// Switching provider found no default model there, so the old model name was kept.
    kept_model: bool,
    /// The conversation already has messages (and so something cached by the provider).
    has_history: bool,
}

/// Things the user should know about a settings switch.
fn switch_warnings(f: &SwitchFacts) -> Vec<String> {
    let mut out = Vec::new();
    if f.effort_asked && !f.uses_effort {
        out.push(format!(
            "{} ignores the effort setting; only Anthropic models use it",
            f.after.0
        ));
    }
    if f.kept_model {
        out.push(format!(
            "{} has no default model, so `{}` from the previous provider is still set; \
             pick one with /model",
            f.after.0, f.after.1
        ));
    }
    let effort_matters = f.uses_effort && f.before.2 != f.after.2;
    if f.has_history && (f.before.0 != f.after.0 || f.before.1 != f.after.1 || effort_matters) {
        out.push(
            "the provider's prompt cache for this conversation is lost; the next request \
             rebuilds it and costs more"
                .to_string(),
        );
    }
    out
}

impl Chat {
    /// End the language servers of the session at rest. One whose turn is still running is
    /// killed when its task is dropped at exit.
    async fn shutdown_servers(&self) {
        if let Slot::Ready(s) = &self.slot {
            s.shutdown_servers().await;
        }
    }

    /// Returns the closing summary to print once the terminal is restored.
    async fn run_loop(
        &mut self,
        terminal: &mut Terminal,
        app: &mut App,
        mut rx: UnboundedReceiver<Msg>,
    ) -> Result<Option<String>> {
        let mut quit = false;
        let mut dirty = true;
        while !quit {
            if dirty {
                terminal.draw(|f| render::draw(f, app))?;
            }
            let Some(first) = rx.recv().await else { break };
            // Handle everything that is already waiting before drawing again, so a fast
            // stream of text costs one frame per wakeup rather than one per fragment.
            dirty = false;
            let mut next = Some(first);
            while let Some(msg) = next {
                dirty |= self.handle(msg, app, &mut quit);
                next = rx.try_recv().ok();
            }
        }
        Ok(self.shutdown(&mut rx).await)
    }

    /// Returns whether the screen needs redrawing.
    fn handle(&mut self, msg: Msg, app: &mut App, quit: &mut bool) -> bool {
        match msg {
            Msg::Terminated(signal) => {
                self.exit_code = signal_exit_code(signal);
                *quit = true;
            }
            Msg::Fatal(why) => {
                self.fatal = Some(why);
                *quit = true;
            }
            Msg::Ui(Event::Tick) => {
                let busy = app.is_busy();
                app.update(Event::Tick);
                return busy;
            }
            Msg::Ui(event) => {
                for effect in app.update(event) {
                    self.execute(effect, app, quit);
                }
            }
            Msg::TurnDone { session, result } => {
                self.running_session = None;
                if let Some(e) = session.take_save_error() {
                    app.push_notice(NoticeLevel::Warning, e);
                }
                self.slot = Slot::Ready(session);
                self.cancel = None;
                app.update(Event::TurnFinished(result));
            }
            Msg::ReviewPrepared { seq, result } => {
                if !(self.review_pending && seq == self.review_seq) {
                    return false; // cancelled meanwhile
                }
                self.review_pending = false;
                match result {
                    Ok(ReviewPrepared::Ready(prompt)) => self.start_turn(prompt, true, app),
                    Ok(ReviewPrepared::Nothing(message)) => {
                        app.push_notice(NoticeLevel::Info, message);
                        app.update(Event::TurnFinished(Ok(FinishReason::EndTurn)));
                    }
                    Err(e) => {
                        app.update(Event::TurnFinished(Err(e)));
                    }
                }
            }
            Msg::TurnLost(e) => {
                self.cancel = None;
                app.update(Event::TurnFinished(Err(format!("the turn crashed: {e}"))));
                self.reopen_lost_session(app);
            }
        }
        true
    }

    fn execute(&mut self, effect: Effect, app: &mut App, quit: &mut bool) {
        match effect {
            Effect::SendPrompt(text) => self.start_turn(text, false, app),
            Effect::Review { range } => self.start_review(range),
            Effect::Compact { focus } => self.start_compaction(focus, app),
            Effect::CancelTurn => {
                if let Some(c) = &self.cancel {
                    c.cancel();
                } else if std::mem::take(&mut self.review_pending) {
                    // still looking at the change: there is no turn to stop, only an answer to drop
                    app.update(Event::TurnFinished(Ok(FinishReason::Cancelled)));
                }
            }
            Effect::AnswerPermission { id, answer } => self.replies.answer(id, answer),
            Effect::PlanUndo { steps } => self.plan_undo(steps, app),
            Effect::ApplyUndo { steps, force } => self.apply_undo(steps, force, app),
            Effect::ListSessions => match open_store() {
                Ok(store) => {
                    let mut list = store.list();
                    list.truncate(DEFAULT_SESSION_LIMIT);
                    app.push_notice(
                        NoticeLevel::Info,
                        format_sessions(&list).trim_end().to_string(),
                    );
                }
                Err(e) => app.push_notice(NoticeLevel::Error, format!("{e:#}")),
            },
            Effect::ShowUsage => match usage_text(false) {
                Ok(text) => app.push_notice(NoticeLevel::Info, text),
                Err(e) => app.push_notice(NoticeLevel::Error, format!("{e:#}")),
            },
            Effect::ShowContext => match self.context_view() {
                Ok(view) => {
                    app.update(Event::Context(Box::new(view)));
                }
                Err(why) => app.push_notice(NoticeLevel::Info, why),
            },
            Effect::CopyToClipboard(text) => {
                if crate::clipboard::copy(&text) {
                    app.push_notice(
                        NoticeLevel::Info,
                        format!("sent {} characters to the clipboard", text.chars().count()),
                    );
                } else {
                    app.push_notice(
                        NoticeLevel::Warning,
                        "the selection is too large for the terminal clipboard (OSC 52); \
                         only a native clipboard tool, if any, got it",
                    );
                }
            }
            Effect::SetModel(m) => self.switch(app, None, Some(m), None),
            Effect::SetEffort(e) => self.switch(app, None, None, Some(e)),
            Effect::SetProvider(p) => self.switch(app, Some(p), None, None),
            Effect::NewSession => self.new_session(app),
            Effect::Quit => *quit = true,
        }
    }

    /// What `/context` shows, or why there is nothing to show. A resumed session that has
    /// not been prompted yet is not open (opening starts its servers), so its view has the
    /// system prompt and the loaded messages but not the tools.
    fn context_view(&self) -> Result<ContextView, &'static str> {
        match &self.slot {
            Slot::Ready(s) => Ok(ContextView {
                request: s.agent.request_for(&s.messages),
                note: None,
                tools_known: true,
            }),
            Slot::Prepared(p) => {
                let messages = p.previous.as_ref().map_or(&[][..], |(_, m)| m.as_slice());
                resumed_context(&p.choice.model, messages).ok_or(NO_CONTEXT_YET)
            }
            Slot::Empty => Err(NO_CONTEXT_YET),
            Slot::Running => {
                Err("the running turn owns the conversation; try again when it finishes")
            }
        }
    }

    /// The session `/undo` and friends act on, if one exists yet.
    fn session_id(&self) -> Option<String> {
        match &self.slot {
            Slot::Ready(s) => Some(s.id.clone()),
            Slot::Prepared(p) => p.previous.as_ref().map(|(m, _)| m.id.clone()),
            Slot::Running | Slot::Empty => None,
        }
    }

    fn plan_undo(&mut self, steps: usize, app: &mut App) {
        let result = (|| -> Result<UndoPreview, String> {
            let id = self
                .session_id()
                .ok_or("nothing to undo yet: this session has not changed any files")?;
            let store = open_store().map_err(|e| format!("{e:#}"))?;
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            let plan = store
                .plan_undo(&id, steps, &cwd)
                .map_err(|e| e.to_string())?;
            Ok(UndoPreview {
                text: format_plan(&plan),
                needs_force: plan.conflicts().next().is_some() || plan.other_workspace,
            })
        })();
        app.update(Event::UndoPlan { steps, result });
    }

    fn apply_undo(&mut self, steps: usize, force: bool, app: &mut App) {
        let result = (|| -> Result<String, String> {
            let id = self.session_id().ok_or("no session")?;
            let store = open_store().map_err(|e| format!("{e:#}"))?;
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            let plan = store
                .plan_undo(&id, steps, &cwd)
                .map_err(|e| e.to_string())?;
            let report = store.apply_undo(&plan, force).map_err(|e| e.to_string())?;
            Ok(format!(
                "undone: {} file{} restored, {} deleted. The model will be told on your next message.",
                report.restored,
                plural(report.restored),
                report.deleted
            ))
        })();
        match result {
            Ok(text) => app.push_notice(NoticeLevel::Info, text),
            Err(e) => app.push_notice(NoticeLevel::Error, e),
        }
    }

    /// Change provider, model or effort. The conversation is kept; what the new model
    /// cannot read of it is dropped by the provider when a request is built.
    fn switch(
        &mut self,
        app: &mut App,
        provider: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) {
        if matches!(self.slot, Slot::Running) {
            app.push_notice(
                NoticeLevel::Warning,
                "wait for the running turn to finish first",
            );
            return;
        }
        let st = &app.status;
        let mut want = Requested {
            provider: Some(st.provider.clone()),
            model: Some(st.model.clone()),
            effort: st.effort.parse::<Effort>().ok(),
            provider_override: self.requested.provider_override.clone(),
        };
        let switching_provider = provider.is_some();
        let effort_asked = effort.is_some();
        let before = (st.provider.clone(), st.model.clone(), st.effort.clone());
        let mut kept_model = false;
        if let Some(p) = provider {
            want.provider = Some(p);
            // the old provider's model name rarely exists on the new one
            want.model = None;
        }
        if let Some(m) = model {
            want.model = Some(m);
        }
        if let Some(e) = effort {
            want.effort = e.parse::<Effort>().ok();
        }
        let choice = match choose(&self.config, &want, None) {
            Ok(c) => c,
            Err(first) if switching_provider => {
                // no default model there: keep the current model name, which `/model` can fix
                want.model = Some(st.model.clone());
                match choose(&self.config, &want, None) {
                    Ok(c) => {
                        kept_model = true;
                        c
                    }
                    Err(_) => {
                        app.push_notice(NoticeLevel::Error, format!("{first:#}"));
                        return;
                    }
                }
            }
            Err(e) => {
                app.push_notice(NoticeLevel::Error, format!("{e:#}"));
                return;
            }
        };
        let (provider_name, model, effort) = (
            choice.provider_name.clone(),
            choice.model.clone(),
            choice.effort,
        );
        let has_history = match &self.slot {
            Slot::Ready(s) => !s.messages.is_empty(),
            Slot::Prepared(p) => p.previous.as_ref().is_some_and(|(_, m)| !m.is_empty()),
            Slot::Running | Slot::Empty => false,
        };
        let warnings = switch_warnings(&SwitchFacts {
            before: (&before.0, &before.1, &before.2),
            after: (&provider_name, &model, effort.as_str()),
            effort_asked,
            uses_effort: choice.uses_effort,
            kept_model,
            has_history,
        });
        match &mut self.slot {
            Slot::Ready(s) => {
                s.agent.set_provider(choice.provider);
                s.agent.set_model(&choice.model);
                let (p, m, e) = (provider_name.clone(), model.clone(), effort);
                if let Err(err) = s.store.update_meta(&s.id, move |meta| {
                    meta.provider = Some(p);
                    meta.model = Some(m);
                    meta.effort = Some(e.as_str().to_string());
                }) {
                    app.push_notice(NoticeLevel::Warning, err.to_string());
                }
            }
            Slot::Prepared(p) => p.choice = choice,
            Slot::Running | Slot::Empty => {}
        }
        self.requested = Requested {
            provider: Some(provider_name.clone()),
            model: Some(model.clone()),
            effort: Some(effort),
            provider_override: self.requested.provider_override.clone(),
        };
        app.update(Event::Settings {
            provider: provider_name,
            model,
            effort: effort.as_str().to_string(),
        });
        for w in warnings {
            app.push_notice(NoticeLevel::Warning, w);
        }
    }

    /// The session moved into a turn task that died. Dropping it released its lock and
    /// everything it had saved is on disk, so open it again from there and carry on with
    /// the same conversation rather than silently starting a new one.
    fn reopen_lost_session(&mut self, app: &mut App) {
        let reopened = match self.running_session.take() {
            Some(id) => prepare(&self.config, &self.requested, &Resume::Id(id.clone()))
                .map(|p| (id, p))
                .map_err(|e| format!("{e:#}")),
            None => Err("the session is unknown".to_string()),
        };
        match reopened {
            Ok((id, mut prepared)) => {
                for w in std::mem::take(&mut prepared.warnings) {
                    app.push_notice(NoticeLevel::Warning, w);
                }
                app.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "session {id} is still open with what was saved before the crash; \
                         send your message again"
                    ),
                );
                self.slot = Slot::Prepared(Box::new(prepared));
            }
            Err(e) => {
                app.push_notice(
                    NoticeLevel::Error,
                    format!(
                        "could not reopen the session ({e}); the next message starts a new one"
                    ),
                );
                self.slot = Slot::Empty;
            }
        }
    }

    /// `/clear`: the next prompt starts a new session with the settings now in use.
    fn new_session(&mut self, app: &App) {
        if matches!(self.slot, Slot::Running) {
            return;
        }
        let st = &app.status;
        self.requested = Requested {
            provider: Some(st.provider.clone()),
            model: Some(st.model.clone()),
            effort: st.effort.parse::<Effort>().ok(),
            provider_override: self.requested.provider_override.clone(),
        };
        // what this process has spent stays counted against the budget
        self.options.carried_spend = st.carried();
        self.slot = Slot::Empty;
    }

    /// `/review`: look at the change on a blocking thread (git status and tree walks can
    /// take a while in a big repository, and the screen must keep redrawing and answering
    /// keys), then start a turn that may only inspect, or say that there is nothing to
    /// review (no model call). The app is already busy; [`Msg::ReviewPrepared`] ends that.
    fn start_review(&mut self, range: Option<String>) {
        self.review_seq += 1;
        self.review_pending = true;
        let config = self.config.clone();
        spawn_review_prep(&self.tx, self.review_seq, move || {
            prepare_here(&config, range.as_deref(), true)
        });
    }

    /// Open the session the next turn runs in (starting or resuming it), with a fresh
    /// cancel token. `listing` is what the session list shows for a new session. On a
    /// failure the app is told the turn is over and `None` comes back.
    fn open_for_turn(
        &mut self,
        listing: &str,
        app: &mut App,
    ) -> Option<(Session, CancellationToken)> {
        let opened = match std::mem::replace(&mut self.slot, Slot::Running) {
            Slot::Ready(s) => Ok(*s),
            Slot::Prepared(p) => p.open(&self.config, &self.options, listing),
            Slot::Empty => prepare(&self.config, &self.requested, &Resume::New)
                .and_then(|p| p.open(&self.config, &self.options, listing)),
            Slot::Running => {
                self.slot = Slot::Running;
                return None;
            }
        };
        let mut session = match opened {
            Ok(s) => s,
            Err(e) => {
                self.slot = Slot::Empty;
                app.update(Event::TurnFinished(Err(format!("{e:#}"))));
                return None;
            }
        };
        for w in std::mem::take(&mut session.warnings) {
            app.push_notice(NoticeLevel::Warning, w);
        }
        self.running_session = Some(session.id.clone());
        let cancel = CancellationToken::new();
        session.set_cancel(cancel.clone());
        self.cancel = Some(cancel.clone());
        Some((session, cancel))
    }

    /// Run `work` on the session in a task of its own and report back with
    /// [`Msg::TurnDone`] (or [`Msg::TurnLost`] if the task dies).
    fn spawn_turn<F>(&self, mut session: Session, work: F)
    where
        F: for<'a> FnOnce(
                &'a mut Session,
                UnboundedSender<Msg>,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<FinishReason, String>> + Send + 'a>,
            > + Send
            + 'static,
    {
        let events = self.tx.clone();
        let handle = tokio::spawn(async move {
            let result = work(&mut session, events).await;
            (session, result)
        });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match handle.await {
                Ok((session, result)) => Msg::TurnDone {
                    session: Box::new(session),
                    result,
                },
                Err(e) => Msg::TurnLost(e.to_string()),
            };
            let _ = tx.send(msg);
        });
    }

    /// Run `text` as the next turn. A `review` turn cannot edit files or use the shell.
    fn start_turn(&mut self, text: String, review: bool, app: &mut App) {
        // what the session listing shows for a session whose first turn this is
        let listing = if review {
            REVIEW_LISTING
        } else {
            text.as_str()
        };
        let Some((session, _cancel)) = self.open_for_turn(listing, app) else {
            return;
        };
        session
            .review_lock
            .set(review.then_some(LintAccess::AlwaysAsk));
        self.spawn_turn(session, move |session, events| {
            Box::pin(async move {
                session
                    .run_turn(&text, &mut |ev| {
                        let _ = events.send(Msg::Ui(Event::Agent(ev)));
                    })
                    .await
                    .map(|o| o.finish)
                    .map_err(|e| e.to_string())
            })
        });
    }

    /// `/compact`: ask the model for a summary of the older turns, on a task of its own so
    /// that the screen stays alive and Ctrl-C can cancel it. It ends like a turn.
    fn start_compaction(&mut self, focus: Option<String>, app: &mut App) {
        let has_history = match &self.slot {
            Slot::Ready(s) => !s.messages.is_empty(),
            Slot::Prepared(p) => p.previous.as_ref().is_some_and(|(_, m)| !m.is_empty()),
            Slot::Running | Slot::Empty => false,
        };
        if !has_history {
            app.push_notice(NoticeLevel::Info, NOTHING_TO_COMPACT);
            app.update(Event::TurnFinished(Ok(FinishReason::EndTurn)));
            return;
        }
        let Some((session, _cancel)) = self.open_for_turn("", app) else {
            return;
        };
        self.spawn_turn(session, move |session, events| {
            Box::pin(async move {
                let result = session
                    .compact(focus.as_deref(), &mut |ev| {
                        let _ = events.send(Msg::Ui(Event::Agent(ev)));
                    })
                    .await;
                match result {
                    Ok(_) => Ok(FinishReason::EndTurn),
                    Err(CompactError::Cancelled) => Ok(FinishReason::Cancelled),
                    Err(e @ CompactError::NothingToCompact) => {
                        let _ = events.send(Msg::Ui(Event::Notice(Notice::new(
                            NoticeLevel::Info,
                            e.to_string(),
                        ))));
                        Ok(FinishReason::EndTurn)
                    }
                    Err(e) => Err(e.to_string()),
                }
            })
        });
    }

    /// Stop a running turn and give it a moment to record its (estimated) usage.
    async fn shutdown(&mut self, rx: &mut UnboundedReceiver<Msg>) -> Option<String> {
        if matches!(self.slot, Slot::Running) {
            if let Some(c) = &self.cancel {
                c.cancel();
            }
            let wait = async {
                while let Some(msg) = rx.recv().await {
                    if let Msg::TurnDone { session, .. } = msg {
                        self.slot = Slot::Ready(session);
                        return;
                    }
                    if matches!(msg, Msg::TurnLost(_)) {
                        return;
                    }
                }
            };
            let _ = tokio::time::timeout(SHUTDOWN_WAIT, wait).await;
        }
        match &self.slot {
            Slot::Ready(s) if s.agent.usage().total().requests > 0 || s.messages.len() > 1 => {
                Some(session_status_line(s))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANTH: &str = "anthropic";
    const LOCAL: &str = "local";

    #[test]
    fn a_resumed_session_shows_its_messages_in_context_before_it_is_opened() {
        assert!(resumed_context("m", &[]).is_none());
        let view = resumed_context("m", &[Message::user_text("earlier")]).unwrap();
        assert_eq!(view.request.model, "m");
        assert_eq!(view.request.system, system_prompt());
        assert_eq!(view.request.messages, vec![Message::user_text("earlier")]);
        assert!(!view.tools_known && view.note.is_some());
    }

    #[test]
    fn a_panicking_helper_asks_the_loop_to_end_the_session() {
        let (tx, mut rx) = unbounded_channel::<Msg>();
        // a helper that finishes normally says nothing
        let quiet = tx.clone();
        std::thread::spawn(move || {
            let _notice = DeathNotice {
                tx: quiet,
                what: "quiet",
            };
        })
        .join()
        .unwrap();
        assert!(rx.try_recv().is_err());
        let dying = tx.clone();
        let result = std::thread::spawn(move || {
            let _notice = DeathNotice {
                tx: dying,
                what: "test helper",
            };
            panic!("boom");
        })
        .join();
        assert!(result.is_err());
        match rx.try_recv() {
            Ok(Msg::Fatal(why)) => assert_eq!(why, "the test helper stopped unexpectedly"),
            _ => panic!("expected Msg::Fatal"),
        }
    }

    #[tokio::test]
    async fn review_preparation_runs_off_the_loop_and_reports_back() {
        let (tx, mut rx) = unbounded_channel::<Msg>();
        // the work blocks until released: the caller is not held up by it
        let (release, wait) = std::sync::mpsc::channel::<()>();
        spawn_review_prep(&tx, 1, move || {
            wait.recv().unwrap();
            Ok(ReviewPrepared::Nothing("nothing to review: x".into()))
        });
        assert!(rx.try_recv().is_err(), "nothing arrives while it works");
        release.send(()).unwrap();
        match rx.recv().await {
            Some(Msg::ReviewPrepared { seq: 1, result }) => {
                assert_eq!(
                    result,
                    Ok(ReviewPrepared::Nothing("nothing to review: x".into()))
                );
            }
            _ => panic!("expected the prepared review"),
        }
        // a panic becomes an error for the screen, not a dead loop
        spawn_review_prep(&tx, 2, || panic!("boom"));
        match rx.recv().await {
            Some(Msg::ReviewPrepared {
                seq: 2,
                result: Err(e),
            }) => {
                assert!(e.contains("looking at the change failed"), "{e}");
            }
            _ => panic!("expected an error"),
        }
    }

    #[test]
    fn signals_exit_with_128_plus_their_number() {
        // (signal, exit status)
        for (signal, code) in [(1, 129), (2, 130), (3, 131), (15, 143)] {
            assert_eq!(signal_exit_code(signal), code);
        }
    }

    #[test]
    fn only_a_second_signal_forces_the_exit() {
        let e = Escalation::default();
        assert!(!e.is_repeat());
        assert!(e.is_repeat());
        assert!(e.is_repeat());
    }

    fn facts<'a>(
        before: (&'a str, &'a str, &'a str),
        after: (&'a str, &'a str, &'a str),
    ) -> SwitchFacts<'a> {
        SwitchFacts {
            before,
            after,
            effort_asked: false,
            uses_effort: after.0 == ANTH,
            kept_model: false,
            has_history: true,
        }
    }

    #[test]
    fn switch_warning_table() {
        let a = (ANTH, "opus", "high");
        let cache = "prompt cache";
        // (facts, substrings expected one per warning, in order)
        let cases: Vec<(SwitchFacts, Vec<&str>)> = vec![
            // effort ignored on a non-Anthropic provider, nothing cached changes
            (
                SwitchFacts {
                    effort_asked: true,
                    ..facts((LOCAL, "m", "high"), (LOCAL, "m", "low"))
                },
                vec!["local ignores the effort setting"],
            ),
            // effort change on Anthropic with history rebuilds the cache
            (
                SwitchFacts {
                    effort_asked: true,
                    ..facts(a, (ANTH, "opus", "low"))
                },
                vec![cache],
            ),
            // model change with history
            (facts(a, (ANTH, "sonnet", "high")), vec![cache]),
            // no history: nothing to rebuild
            (
                SwitchFacts {
                    has_history: false,
                    ..facts(a, (ANTH, "sonnet", "high"))
                },
                vec![],
            ),
            // nothing changed
            (facts(a, a), vec![]),
            // provider switch that kept the old model name
            (
                SwitchFacts {
                    kept_model: true,
                    ..facts(a, (LOCAL, "opus", "high"))
                },
                vec!["local has no default model, so `opus`", cache],
            ),
        ];
        for (f, expected) in cases {
            let got = switch_warnings(&f);
            assert_eq!(got.len(), expected.len(), "{:?}: {got:?}", f.after);
            for (g, e) in got.iter().zip(&expected) {
                assert!(g.contains(e), "{g:?} lacks {e:?}");
            }
        }
    }
}
