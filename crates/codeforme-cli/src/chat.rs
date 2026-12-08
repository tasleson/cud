//! `codeforme chat`: the interactive TUI. This file is the I/O loop; what things mean is
//! decided by `codeforme_tui::app::App`, and how they look by `codeforme_tui::render`.

use crate::ChatArgs;
use crate::config::Config;
use crate::mock_script;
use crate::report::run_summary;
use crate::setup::{Prepared, Requested, Resume, Session, SessionOptions, prepare};
use crate::terminal::{Terminal, TerminalGuard};
use anyhow::{Result, bail};
use codeforme_core::{CancellationToken, FinishReason, plural};
use codeforme_perm::Mode;
use codeforme_tui::app::{App, Effect, Event, Notice, NoticeLevel};
use codeforme_tui::prompter::{Emit, Replies, TuiPrompter};
use codeforme_tui::ratatui::crossterm::event::{self, Event as TermEvent};
use codeforme_tui::render;
use codeforme_tui::status::Status;
use codeforme_usage::{Cost, Ledger};
use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// How often the spinner advances.
const TICK: Duration = Duration::from_millis(100);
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
    Quit,
}

enum Slot {
    /// Chosen but not started: nothing is written until the first prompt.
    Prepared(Box<Prepared>),
    Ready(Box<Session>),
    Running,
    /// Nothing usable (a start failed); the next prompt starts a new session.
    Empty,
}

struct Chat {
    config: Config,
    requested: Requested,
    options: SessionOptions,
    slot: Slot,
    tx: UnboundedSender<Msg>,
    cancel: Option<CancellationToken>,
    replies: Arc<Replies>,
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
    let mut requested = Requested {
        provider: args.provider.clone(),
        model: args.model.clone(),
        effort: args.effort,
        provider_override: None,
    };
    if let Some(script) = &args.mock_script {
        requested.provider_override = Some(mock_script::load(script)?);
    }
    let resume = Resume::from_flags(args.continue_latest, args.resume.as_deref());
    let prepared = prepare(&config, &requested, &resume)?;

    let mode = if args.yes {
        Mode::AutoYes
    } else if args.read_only {
        Mode::ReadOnly
    } else {
        Mode::Normal
    };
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
        max_tokens: args.max_tokens,
        mode,
        prompter,
        notices: Some(Arc::new(move |text: &str| {
            emit(Event::Notice(Notice::new(NoticeLevel::Warning, text)));
        })),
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
    );
    let mut app = App::new(status, workspace);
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
        replies,
    };
    let (guard, mut terminal) = TerminalGuard::enter()?;
    spawn_input_thread(tx.clone());
    spawn_ticker(tx.clone());
    spawn_signal_watcher(tx);
    let last = chat.run_loop(&mut terminal, &mut app, rx).await;
    drop(terminal);
    drop(guard);
    // The terminal is back to normal: now it is fine to print.
    if let Some(line) = last? {
        eprintln!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

fn spawn_input_thread(tx: UnboundedSender<Msg>) {
    // Blocking reads on their own thread; it ends with the process.
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            let ev = match ev {
                TermEvent::Key(k) => Event::Key(k),
                TermEvent::Mouse(m) => Event::Mouse(m),
                TermEvent::Paste(p) => Event::Paste(p),
                TermEvent::Resize(w, h) => Event::Resize(w, h),
                _ => continue,
            };
            if tx.send(Msg::Ui(ev)).is_err() {
                break;
            }
        }
    });
}

fn spawn_ticker(tx: UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK);
        loop {
            interval.tick().await;
            if tx.send(Msg::Ui(Event::Tick)).is_err() {
                break;
            }
        }
    });
}

/// SIGTERM and SIGHUP (the terminal window closing) end the session cleanly, which also
/// puts the terminal back.
fn spawn_signal_watcher(tx: UnboundedSender<Msg>) {
    use tokio::signal::unix::{SignalKind, signal};
    tokio::spawn(async move {
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
        let _ = tx.send(Msg::Quit);
    });
}

impl Chat {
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
            Msg::Quit => *quit = true,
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
                if let Some(e) = session.take_save_error() {
                    app.push_notice(NoticeLevel::Warning, e);
                }
                self.slot = Slot::Ready(session);
                self.cancel = None;
                app.update(Event::TurnFinished(result));
            }
            Msg::TurnLost(e) => {
                self.slot = Slot::Empty;
                self.cancel = None;
                app.update(Event::TurnFinished(Err(format!("the turn crashed: {e}"))));
            }
        }
        true
    }

    fn execute(&mut self, effect: Effect, app: &mut App, quit: &mut bool) {
        match effect {
            Effect::SendPrompt(text) => self.start_turn(text, app),
            Effect::CancelTurn => {
                if let Some(c) = &self.cancel {
                    c.cancel();
                }
            }
            Effect::AnswerPermission { id, answer } => self.replies.answer(id, answer),
            Effect::Quit => *quit = true,
        }
    }

    fn start_turn(&mut self, text: String, app: &mut App) {
        let opened = match std::mem::replace(&mut self.slot, Slot::Running) {
            Slot::Ready(s) => Ok(*s),
            Slot::Prepared(p) => p.open(&self.config, &self.options, &text),
            Slot::Empty => prepare(&self.config, &self.requested, &Resume::New)
                .and_then(|p| p.open(&self.config, &self.options, &text)),
            Slot::Running => {
                self.slot = Slot::Running;
                return;
            }
        };
        let mut session = match opened {
            Ok(s) => s,
            Err(e) => {
                self.slot = Slot::Empty;
                app.update(Event::TurnFinished(Err(format!("{e:#}"))));
                return;
            }
        };
        for w in std::mem::take(&mut session.warnings) {
            app.push_notice(NoticeLevel::Warning, w);
        }
        let cancel = CancellationToken::new();
        session.set_cancel(cancel.clone());
        self.cancel = Some(cancel);
        let events = self.tx.clone();
        let handle = tokio::spawn(async move {
            let result = session
                .run_turn(&text, &mut |ev| {
                    let _ = events.send(Msg::Ui(Event::Agent(ev)));
                })
                .await;
            (session, result)
        });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match handle.await {
                Ok((session, result)) => Msg::TurnDone {
                    session: Box::new(session),
                    result: result.map(|o| o.finish).map_err(|e| e.to_string()),
                },
                Err(e) => Msg::TurnLost(e.to_string()),
            };
            let _ = tx.send(msg);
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
