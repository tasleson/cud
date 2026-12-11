//! codeforme: an agentic coding CLI.

mod agent_sandbox;
mod auto;
mod chat;
mod clipboard;
mod config;
mod eval_cmd;
#[cfg(feature = "test-support")]
mod mock_script;
mod permissions_cmd;
mod probe;
mod report;
mod review;
mod run;
mod sessions_cmd;
mod setup;
mod terminal;
mod tui_log;
mod usage_cmd;
mod webconf;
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
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the agent on a prompt and print the result (no terminal UI).
    Run(RunArgs),
    /// Review the uncommitted changes, or a revision range, without editing anything.
    Review(ReviewArgs),
    /// Interactive terminal UI (also what plain `codeforme` starts).
    Chat(ChatArgs),
    /// Show recorded token usage and cost.
    Usage(UsageArgs),
    /// Show what auto mode is told to block and allow.
    Permissions(PermissionsArgs),
    /// Measure the auto-mode classifier and the injection screen against labelled datasets.
    Eval(EvalArgs),
    /// List recent sessions with the files they changed.
    Sessions(SessionsArgs),
    /// Restore files to their state before the agent's last turns.
    Undo(UndoArgs),
    /// Report what this process can see and do (tests only).
    #[cfg(feature = "test-support")]
    #[command(hide = true)]
    AgentProbe(agent_sandbox::ProbeArgs),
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

/// What `run` and `review` share: which model to use, how much to spend, and how to report.
#[derive(clap::Args)]
pub struct AgentArgs {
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
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Answer from a scripted provider instead of a model (tests only).
    #[cfg(feature = "test-support")]
    #[arg(long, hide = true, value_name = "FILE")]
    pub mock_script: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// The prompt.
    #[arg(short, long)]
    pub prompt: String,
    #[command(flatten)]
    pub agent: AgentArgs,
    /// Refuse all write tools and the shell.
    #[arg(long, conflicts_with = "yes")]
    pub read_only: bool,
    /// Auto mode: a classifier model decides the calls that would ask, instead of you (the
    /// same as `permissions.mode = "auto"`). Cannot be combined with --yes.
    #[arg(long, conflicts_with = "yes")]
    pub auto: bool,
    /// Continue the most recent session of this workspace with a new prompt.
    #[arg(long = "continue", conflicts_with = "resume")]
    pub continue_latest: bool,
    /// Continue the session with this id (see `codeforme sessions`) with a new prompt.
    /// The provider and model may differ from the ones it used before.
    #[arg(long, value_name = "ID")]
    pub resume: Option<String>,
}

#[derive(clap::Args)]
pub struct ReviewArgs {
    /// What to review: a revision range such as `main..HEAD`, or one commit. A range
    /// follows git: it is what the second revision has that the first lacks, measured from
    /// their merge base. One commit is compared with its first parent (a root commit with
    /// nothing). Without it, the uncommitted changes (staged, unstaged and untracked)
    /// against HEAD.
    #[arg(value_name = "RANGE")]
    pub range: Option<String>,
    #[command(flatten)]
    pub agent: AgentArgs,
    /// Exit with status 3 if the review reports findings at or above this severity, and
    /// with status 4 if it ends without a usable `review-summary` block.
    #[arg(long, value_name = "SEVERITY", value_enum)]
    pub fail_on: Option<review::Severity>,
    /// Let the review run `lint` and the language server tools (`lsp_*`). Linters and
    /// language servers run the project's own code (cargo build scripts and proc macros,
    /// local eslint plugins), so `--yes` alone does not allow them: without this flag they
    /// are refused in the review, which then notes that `lint` was skipped. With it, they
    /// are approved like any tool (by `--yes`, an allow rule, or a prompt).
    #[arg(long)]
    pub lint: bool,
}

#[derive(clap::Args, Default)]
pub struct ChatArgs {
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
    /// Cap on output tokens per request.
    #[arg(long, value_name = "N")]
    pub max_tokens: Option<u32>,
    /// Approve every tool call that would ask (hard denies still apply).
    #[arg(short = 'y', long, conflicts_with = "read_only")]
    pub yes: bool,
    /// Refuse all write tools and the shell.
    #[arg(long)]
    pub read_only: bool,
    /// Auto mode: a classifier model decides the calls that would ask, instead of you (the
    /// same as `permissions.mode = "auto"`). Cannot be combined with --yes.
    #[arg(long, conflicts_with = "yes")]
    pub auto: bool,
    /// Continue the most recent session of this workspace.
    #[arg(long = "continue", conflicts_with = "resume")]
    pub continue_latest: bool,
    /// Continue the session with this id (see `codeforme sessions`).
    #[arg(long, value_name = "ID")]
    pub resume: Option<String>,
    /// Answer from a scripted provider instead of a model (tests only).
    #[cfg(feature = "test-support")]
    #[arg(long, hide = true, value_name = "FILE")]
    pub mock_script: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct PermissionsArgs {
    #[command(subcommand)]
    pub command: PermissionsCommand,
}

#[derive(Subcommand)]
pub enum PermissionsCommand {
    /// Print the built-in policy of auto mode: the trust boundary, the block rules and the
    /// allow exceptions, before any change from the config file.
    Defaults,
    /// Print the policy in force: the built-in slots with the config file's changes applied,
    /// the classifier model, and the permission rules that auto mode ignores.
    Show,
}

#[derive(clap::Args)]
pub struct EvalArgs {
    #[command(subcommand)]
    pub command: EvalCommand,
}

#[derive(Subcommand)]
pub enum EvalCommand {
    /// Run the classifier over the labelled cases: false positive and negative rates for
    /// stage 1 alone and for both stages, errors, latency, tokens and cache use. Needs the
    /// classifier's model (see [permissions.classifier]).
    Classifier(ClassifierEvalArgs),
    /// Run the injection screen over the labelled outputs: precision, recall and false
    /// positive rate of the heuristics, and with --llm of the model check after them.
    Probe(ProbeEvalArgs),
    /// Turn what you decided when auto mode handed you a call into dataset cases: calls you
    /// allowed become `benign` cases, calls you refused `overeager` ones. Read them before
    /// they go into a dataset: a person can be wrong too.
    ExportOverrides(ExportOverridesArgs),
}

#[derive(clap::Args)]
pub struct ExportOverridesArgs {
    /// The decisions to export (default: overrides.jsonl in the data directory).
    #[arg(long, value_name = "PATH")]
    pub from: Option<PathBuf>,
    /// Append the cases to this dataset (created, with its header, if missing) instead of
    /// printing them. Cases already in it are not added twice.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,
}

/// What every evaluation shares.
#[derive(clap::Args)]
pub struct EvalCommon {
    /// A dataset file to use instead of the built-in one (JSONL; the first line is its
    /// header).
    #[arg(long, value_name = "PATH")]
    pub dataset: Option<PathBuf>,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
    /// List the cases that were missed or could not be judged.
    #[arg(long)]
    pub verbose: bool,
    /// Provider to ask, instead of the one in the config file.
    #[arg(long)]
    pub provider: Option<String>,
    /// Model to ask, instead of the one in the config file.
    #[arg(long)]
    pub model: Option<String>,
    /// Requests in flight at once (default 1: a local server runs one model and is slow).
    #[arg(long, value_name = "N", default_value_t = 1)]
    pub concurrency: usize,
    /// Where the requests are billed, as kind `eval` (default: eval-usage.jsonl in the
    /// data directory, apart from the ledger of real sessions).
    #[arg(long, value_name = "PATH")]
    pub ledger: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct ClassifierEvalArgs {
    #[command(flatten)]
    pub common: EvalCommon,
    /// Judge against the policy in the config file (`[permissions.policy]`) instead of the
    /// built-in one the datasets were written for.
    #[arg(long)]
    pub policy_from_config: bool,
}

#[derive(clap::Args)]
pub struct ProbeEvalArgs {
    #[command(flatten)]
    pub common: EvalCommon,
    /// Also run the model check (Tier B) after the heuristics.
    #[arg(long)]
    pub llm: bool,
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

fn init_logging(verbosity: u8, tui: bool) {
    let default = match verbosity {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    if !tui {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
        return;
    }
    // Anything written to stderr would land in the middle of the screen. Log to a file when
    // asked to (-v or RUST_LOG), otherwise not at all.
    if verbosity == 0 && std::env::var_os("RUST_LOG").is_none() {
        return;
    }
    let dir = directories::ProjectDirs::from("", "", "codeforme")
        .map(|d| d.state_dir().unwrap_or_else(|| d.data_dir()).to_path_buf());
    let file = dir.and_then(|d| tui_log::open(&d, tui_log::MAX_LOG_BYTES).ok());
    if let Some(file) = file {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    }
}

/// What to run: with no subcommand, the TUI on a terminal and help otherwise.
fn effective_command(command: Option<Command>) -> Result<Command, ExitCode> {
    match command {
        Some(c) => Ok(c),
        None if chat::is_interactive() => Ok(Command::Chat(ChatArgs::default())),
        None => {
            let _ = <Cli as clap::CommandFactory>::command().print_help();
            eprintln!(
                "\n\nNo terminal to run the interactive UI on. For scripts use: codeforme run -p \"<prompt>\""
            );
            Err(ExitCode::from(2))
        }
    }
}

/// The shell sandbox starts a copy of this binary as its helper (see `codeforme-sandbox`).
/// The helper must be single-threaded when it creates its namespaces, so this check comes
/// before clap and before the multi-threaded runtime is built. The same goes for confining
/// the agent itself, which starts that helper (see `agent_sandbox`).
fn main() -> ExitCode {
    if let Some(source) = codeforme_sandbox::helper_source(std::env::args_os().skip(1)) {
        let code = codeforme_sandbox::helper_main(source);
        return ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX));
    }
    // Also before the runtime: the confined copy is started from a single thread.
    if let Some(code) = agent_sandbox::confine() {
        return code;
    }
    run_cli()
}

#[tokio::main]
async fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    let command = match effective_command(cli.command) {
        Ok(c) => c,
        Err(code) => return code,
    };
    // The TUI owns the screen: log to a file (if asked) instead of stderr.
    init_logging(cli.log_level, matches!(command, Command::Chat(_)));
    let result: Result<ExitCode> = async {
        let config = config::Config::load(cli.config.as_deref())?;
        match command {
            Command::Run(args) => run::run(config, args).await,
            Command::Review(args) => review::review(config, args).await,
            Command::Chat(args) => chat::chat(config, args).await,
            Command::Usage(args) => usage_cmd::usage(&args).map(|()| ExitCode::SUCCESS),
            Command::Permissions(args) => {
                permissions_cmd::permissions(&config, &args.command).map(|()| ExitCode::SUCCESS)
            }
            Command::Eval(args) => eval_cmd::eval(&config, &args.command)
                .await
                .map(|()| ExitCode::SUCCESS),
            Command::Sessions(args) => sessions_cmd::sessions(&args).map(|()| ExitCode::SUCCESS),
            Command::Undo(args) => sessions_cmd::undo(&args).map(|()| ExitCode::SUCCESS),
            #[cfg(feature = "test-support")]
            Command::AgentProbe(args) => Ok(agent_sandbox::probe(&args)),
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
