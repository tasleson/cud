//! codeforme: an agentic coding CLI.

mod config;
mod report;
mod run;
mod sessions_cmd;
mod setup;
mod usage_cmd;
mod wiring;

use anyhow::Result;
use clap::{Parser, Subcommand};
use codeforme_providers::anthropic::Effort;
use std::path::PathBuf;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "codeforme",
    version,
    about = "An agentic coding assistant with exact token and cost accounting"
)]
struct Cli {
    /// Increase log verbosity (-v info, -vv debug, -vvv trace); RUST_LOG overrides.
    #[arg(short = 'v', action = clap::ArgAction::Count, global = true)]
    log_level: u8,
    /// Config file (default: $XDG_CONFIG_HOME/codeforme/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the agent on a prompt.
    Run(RunArgs),
    /// Show recorded token usage and cost.
    Usage(UsageArgs),
    /// List recent sessions with the files they changed.
    Sessions(SessionsArgs),
    /// Restore files to their state before the agent's last turns.
    Undo(UndoArgs),
}

#[derive(clap::Args)]
pub struct SessionsArgs {
    /// Show at most this many sessions (default 20).
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(clap::Args)]
pub struct UndoArgs {
    /// Session id (default: the most recent session with changes).
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    /// How many turns to undo, newest first (default 1). A turn is one model
    /// message and all the file changes made in response to it.
    #[arg(long, value_name = "N")]
    pub steps: Option<usize>,
    /// Do not ask for confirmation.
    #[arg(short, long)]
    pub yes: bool,
    /// Also undo files that changed since the agent last wrote them (by you or by the
    /// shell), discarding those changes.
    #[arg(long)]
    pub force: bool,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// The prompt.
    #[arg(short, long)]
    pub prompt: String,
    /// Provider: anthropic, openai, or a name from [providers.<name>] in the config.
    #[arg(long)]
    pub provider: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
    /// Reasoning effort (Anthropic).
    #[arg(long, value_parser = effort_parser())]
    pub effort: Option<Effort>,
    /// Stop before starting a request once spend reaches this many USD.
    #[arg(long, value_name = "USD")]
    pub budget: Option<f64>,
    /// Cap on output tokens per request (Anthropic defaults to 64000; other providers
    /// use their own default unless set here or in the config).
    #[arg(long, value_name = "N")]
    pub max_tokens: Option<u32>,
    /// Emit machine-readable JSON lines instead of plain text.
    #[arg(long)]
    pub json: bool,
    /// Show tool call inputs and results.
    #[arg(long)]
    pub verbose: bool,
    /// Approve every tool call that would ask (hard denies still apply).
    #[arg(short = 'y', long, conflicts_with = "read_only")]
    pub yes: bool,
    /// Refuse all write tools and the shell.
    #[arg(long)]
    pub read_only: bool,
    /// Continue the most recent session of this workspace with a new prompt.
    #[arg(long = "continue", conflicts_with = "resume")]
    pub continue_latest: bool,
    /// Continue the session with this id (see `codeforme sessions`) with a new prompt.
    /// The provider and model may differ from the ones it used before.
    #[arg(long, value_name = "ID")]
    pub resume: Option<String>,
}

#[derive(clap::Args)]
pub struct UsageArgs {
    /// Today's usage (default).
    #[arg(long, conflicts_with = "all")]
    pub today: bool,
    /// All recorded usage, by day and model.
    #[arg(long)]
    pub all: bool,
}

fn effort_parser() -> impl clap::builder::TypedValueParser<Value = Effort> {
    use clap::builder::{PossibleValuesParser, TypedValueParser};
    PossibleValuesParser::new(Effort::ALL).map(|s| s.parse::<Effort>().expect("validated by clap"))
}

fn init_logging(verbosity: u8) {
    let default = match verbosity {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.log_level);
    let result: Result<ExitCode> = async {
        let config = config::Config::load(cli.config.as_deref())?;
        match cli.command {
            Command::Run(args) => run::run(config, args).await,
            Command::Usage(args) => usage_cmd::usage(&args).map(|()| ExitCode::SUCCESS),
            Command::Sessions(args) => sessions_cmd::sessions(&args).map(|()| ExitCode::SUCCESS),
            Command::Undo(args) => sessions_cmd::undo(&args).map(|()| ExitCode::SUCCESS),
        }
    }
    .await;
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
