//! Confining the agent process itself.
//!
//! The shell tools run in the namespace sandbox, but the in-process tools (the file tools,
//! the web tools, the git tools) run with all of the user's rights. So that they are held to
//! the same view of the host, `codeforme run`, `review` and `chat` start themselves again
//! inside the sandbox of `codeforme-sandbox` and wait for the result. This happens in `main`,
//! before the async runtime exists, because the helper must be single-threaded.
//!
//! The confined copy finds [`codeforme_sandbox::CONFINED_ENV`] in its environment and goes on
//! as the agent. The network stays on (the provider and the web tools need it) and so does
//! the environment (the API keys); what changes is the file system: the host is read-only,
//! the workspace, the directories codeforme keeps its sessions in and every
//! `sandbox_write_paths` entry are writable, and the secret directories are hidden. The
//! commands the agent runs start their own, nested sandbox inside that one.

use crate::config::{Config, OwnDirs};
use crate::{Cli, Command, chat};
use clap::Parser;
use codeforme_sandbox::CONFINED_VALUE;
use codeforme_sandbox::agent::{self, Outcome};
use codeforme_sandbox::launch::Helper;
use codeforme_sandbox::spec::{ExposeAs, Spec};
use codeforme_tools::{SandboxMode, resolve_hide_and_expose};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

/// What the agent runs as the start of the session decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentState {
    /// This command does not run the agent (`usage`, `sessions`, `undo`), or it has not been decided.
    NotApplicable,
    /// Inside the namespace sandbox.
    Confined,
    /// Not confined. `fallback` is set when the settings asked for it and it could not be
    /// done here, which the user must be told; otherwise it is what the settings say.
    Unconfined { why: String, fallback: bool },
}

static STATE: OnceLock<AgentState> = OnceLock::new();

fn decide(state: AgentState) {
    let _ = STATE.set(state);
}

pub fn state() -> AgentState {
    STATE.get().cloned().unwrap_or(AgentState::NotApplicable)
}

/// One line for `--verbose` and the log.
pub fn summary() -> String {
    match state() {
        AgentState::NotApplicable => "not applicable".into(),
        AgentState::Confined => format!("confined ({CONFINED_VALUE})"),
        AgentState::Unconfined { why, .. } => format!("not confined ({why})"),
    }
}

/// What the user must be told at the start of a session: that the agent runs without the
/// confinement that was asked for, and what the settings did to its sandbox.
pub fn warnings(config: &Config) -> Vec<String> {
    match state() {
        AgentState::Unconfined {
            why,
            fallback: true,
        } => vec![format!(
            "agent: not confined ({why}); the file, web and git tools run with all your rights"
        )],
        AgentState::Confined => agent_view(config).1,
        _ => Vec::new(),
    }
}

/// Whether this process was started inside the sandbox by [`confine`]. The marker alone is not
/// believed: it must come with the token of that launch, found again in the sandbox's own
/// `/tmp` (see [`agent::verify_token`]), and the process must be in a user namespace of its
/// own. A marker that reached a process by accident (a codeforme started from inside another
/// user namespace or a container that inherited the variables) therefore does not skip the
/// confinement. A map that cannot be read means no.
fn already_confined() -> bool {
    agent::verify_token()
        && std::fs::read_to_string("/proc/self/uid_map").is_ok_and(|m| !is_initial_uid_map(&m))
}

/// The map of the initial user namespace: every id to itself.
fn is_initial_uid_map(map: &str) -> bool {
    map.split_whitespace().collect::<Vec<_>>() == ["0", "0", "4294967295"]
}

/// What the settings ask for.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Do not confine; the text says why (for `--verbose`).
    Skip(&'static str),
    /// Confine; `required` means failing to is an error and not a fallback.
    Confine { required: bool },
}

fn plan(config: &Config) -> Plan {
    if !config.sandbox_agent() {
        return Plan::Skip("sandbox_agent = false");
    }
    match config.sandbox {
        SandboxMode::Auto => Plan::Confine { required: false },
        SandboxMode::Namespace => Plan::Confine { required: true },
        SandboxMode::Landlock => Plan::Skip("sandbox = \"landlock\" only restricts shell commands"),
        SandboxMode::Off => Plan::Skip("sandbox = \"off\""),
    }
}

/// Decide, in `main` before the runtime is built, whether this process is to be the agent as
/// it is or to start a confined copy of itself. `Some` is the exit status to end with: the
/// confined agent has run, or confinement was required and failed.
pub fn confine() -> Option<ExitCode> {
    if already_confined() {
        decide(AgentState::Confined);
        return None;
    }
    // Anything wrong with the command line or the config is reported by the normal path.
    let cli = Cli::try_parse().ok()?;
    let runs_agent = match &cli.command {
        Some(Command::Run(_) | Command::Review(_) | Command::Chat(_)) => true,
        #[cfg(feature = "test-support")]
        Some(Command::AgentProbe(_)) => true,
        Some(_) => false,
        None => chat::is_interactive(),
    };
    if !runs_agent {
        return None;
    }
    let config = Config::load(cli.config.as_deref()).ok()?;
    let required = match plan(&config) {
        Plan::Skip(why) => {
            decide(AgentState::Unconfined {
                why: why.into(),
                fallback: false,
            });
            return None;
        }
        Plan::Confine { required } => required,
    };
    if let Some(path) = cli.config.as_deref()
        && let Some(dir) = replaced_dir(path)
    {
        return unavailable(
            Failure::missing(required),
            format!(
                "the config file {} is in {dir}, which the sandbox replaces by an empty directory; keep it elsewhere",
                path.display()
            ),
        );
    }
    match start_confined(&config) {
        Ok(Outcome::Exited(code)) => Some(ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX))),
        Ok(Outcome::NotStarted { reason, refused }) => unavailable(
            if refused {
                Failure::Refused
            } else {
                Failure::missing(required)
            },
            reason,
        ),
        Err(reason) => unavailable(Failure::missing(required), reason),
    }
}

/// The directories the sandbox puts empty ones in place of: a file there is not seen by the
/// confined agent.
const REPLACED_DIRS: [&str; 2] = ["/tmp", "/dev/shm"];

fn replaced_dir(path: &Path) -> Option<&'static str> {
    let path = std::path::absolute(path).ok()?;
    REPLACED_DIRS.into_iter().find(|d| path.starts_with(d))
}

/// What a failure to confine the agent means.
#[derive(Clone, Copy)]
enum Failure {
    /// `auto`: run without it and say so.
    Fallback,
    /// `sandbox = "namespace"`: the agent must be confined, and could not be.
    Required,
    /// A path that must be hidden could not be, in any mode: running without the sandbox
    /// would be the way around it.
    Refused,
}

impl Failure {
    /// What not being able to confine means under these settings.
    fn missing(required: bool) -> Failure {
        if required {
            Failure::Required
        } else {
            Failure::Fallback
        }
    }
}

/// Confinement did not happen: either refuse to go on, or (where the settings allow) run
/// without it and say so.
fn unavailable(failure: Failure, why: String) -> Option<ExitCode> {
    let advice = match failure {
        Failure::Fallback => {
            decide(AgentState::Unconfined {
                why,
                fallback: true,
            });
            return None;
        }
        Failure::Required => {
            "sandbox = \"namespace\" requires it: set sandbox = \"auto\" to run the agent unconfined only where namespaces are unavailable, or sandbox_agent = false to run it unconfined (the commands it runs stay sandboxed)"
        }
        Failure::Refused => {
            "this is not a missing feature, and `sandbox = \"auto\"` does not get around it: fix the path named above (a path in sandbox_hide_paths that is a link needs its real path), or set sandbox_agent = false to run the agent unconfined"
        }
    };
    eprintln!("error: the agent cannot be confined: {why}\n{advice}");
    Some(ExitCode::FAILURE)
}

/// What the confined agent needs of the host: the workspace, the directories codeforme
/// writes, the paths the nested sandbox of a command makes writable (a nested user namespace
/// cannot make a read-only mount writable), and what it hides and exposes.
fn agent_view(config: &Config) -> (AgentPaths, Vec<String>) {
    let own = OwnDirs::locate();
    let mut notes = Vec::new();
    let mut write: Vec<PathBuf> = own
        .iter()
        .flat_map(|o| o.writable().map(Path::to_path_buf))
        .collect();
    write.extend(config.sandbox_write_paths.iter().cloned());
    // The sandbox opens every path without following a symbolic link.
    let write = write
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .fold(Vec::new(), |mut all, p| {
            if !all.contains(&p) {
                all.push(p);
            }
            all
        });
    let expose = config
        .sandbox_tuning()
        .map(|t| t.expose_paths)
        .unwrap_or_default();
    let (hide_wanted, expose) = resolve_hide_and_expose(&config.agent_hide_paths(), &expose);
    // The agent's own directories must stay reachable for it. A hidden tree that holds them
    // stays hidden and they are bound back into it (the config directory read-only); only an
    // entry that is one of them is dropped, since hiding them from the agent makes no sense.
    // Each directory as the agent will open it (`name`: the parent resolved, the last part as
    // configured) and as it really is (`real`). They differ when the directory is a link.
    let located = |dir: &Path| -> Option<(PathBuf, PathBuf)> {
        let real = dir.canonicalize().ok()?;
        let name = dir.parent()?.canonicalize().ok()?.join(dir.file_name()?);
        Some((name, real))
    };
    let writable: Vec<(PathBuf, PathBuf)> = own
        .iter()
        .flat_map(|o| o.writable().map(Path::to_path_buf))
        .filter_map(|d| located(&d))
        .collect();
    let config_dir = own.as_ref().and_then(|o| located(&o.config));
    let own_dirs: Vec<&(PathBuf, PathBuf)> = writable.iter().chain(config_dir.as_ref()).collect();
    let mut hide: Vec<PathBuf> = Vec::new();
    for h in hide_wanted {
        if own_dirs.iter().any(|(name, real)| &h == name || &h == real) {
            notes.push(format!(
                "{} is one of codeforme's own directories: hidden from commands, not from the agent",
                h.display()
            ));
        } else {
            hide.push(h);
        }
    }
    let mut expose = expose;
    let mut expose_as = Vec::new();
    for (name, real) in own_dirs {
        let hidden = |p: &Path| hide.iter().any(|h| p.starts_with(h));
        if hidden(real) && !expose.contains(real) {
            expose.push(real.clone());
        }
        // reached through a link: the real directory goes at the link's place too
        if name != real && hidden(name) {
            expose_as.push((real.clone(), name.clone()));
        }
    }
    let read_only: Vec<PathBuf> = config_dir
        .into_iter()
        .flat_map(|(name, real)| [name, real])
        .collect();
    (
        AgentPaths {
            write,
            hide,
            expose,
            expose_as,
            read_only,
        },
        notes,
    )
}

struct AgentPaths {
    write: Vec<PathBuf>,
    hide: Vec<PathBuf>,
    expose: Vec<PathBuf>,
    /// Real directories bound at the place a link to them was (real path, place).
    expose_as: Vec<(PathBuf, PathBuf)>,
    /// Those of `expose` and the places of `expose_as` the agent must not be able to change.
    read_only: Vec<PathBuf>,
}

/// The directories the agent writes must exist to be made writable: the sandbox never
/// creates anything on the host. A failure is left for whoever needs the directory to
/// report, as it would be without the sandbox.
fn create_own_dirs(own: &OwnDirs) {
    use std::os::unix::fs::DirBuilderExt;
    for dir in own.writable() {
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
    }
}

/// The request for the sandbox: this very command line, run again from the same directory.
fn agent_spec(config: &Config) -> Result<Spec, String> {
    if let Some(own) = OwnDirs::locate() {
        create_own_dirs(&own);
    }
    let cwd = std::env::current_dir()
        .and_then(|d| d.canonicalize())
        .map_err(|e| format!("cannot resolve the working directory: {e}"))?;
    let tuning = config.sandbox_tuning().map_err(|e| format!("{e:#}"))?;
    let (paths, _) = agent_view(config);
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut spec = Spec::new(OsStr::new("/proc/self/exe"), &args, &cwd, &cwd);
    spec.write_paths = paths.write.iter().map(|p| p.as_path().into()).collect();
    spec.hide_paths = paths.hide.iter().map(|p| p.as_path().into()).collect();
    spec.expose_paths = paths.expose.iter().map(|p| p.as_path().into()).collect();
    spec.expose_as = paths
        .expose_as
        .iter()
        .map(|(source, at)| ExposeAs {
            source: source.as_path().into(),
            at: at.as_path().into(),
        })
        .collect();
    spec.expose_read_only = paths.read_only.iter().map(|p| p.as_path().into()).collect();
    spec.git_writable = tuning.git_writable;
    spec.tmp_size = tuning.tmp_size;
    spec.landlock = false;
    spec.agent = true;
    // The network is on whatever sandbox_network says: that is for the commands.
    spec.network = true;
    Ok(spec)
}

fn start_confined(config: &Config) -> Result<Outcome, String> {
    let helper = Helper::current_exe().map_err(|e| format!("cannot open the executable: {e}"))?;
    let spec = agent_spec(config)?;
    agent::run(&helper, &spec).map_err(|e| format!("cannot start the sandbox: {e}"))
}

/// What `agent-probe` is asked to look at.
#[cfg(feature = "test-support")]
#[derive(clap::Args)]
pub struct ProbeArgs {
    /// Count the entries of this directory.
    #[arg(long, value_name = "DIR")]
    pub list: Vec<PathBuf>,
    /// Try to create this file.
    #[arg(long, value_name = "FILE")]
    pub write: Vec<PathBuf>,
    /// Try to read this file.
    #[arg(long, value_name = "FILE")]
    pub read: Vec<PathBuf>,
    /// Try to connect to this abstract unix socket.
    #[arg(long, value_name = "NAME")]
    pub abstract_socket: Vec<String>,
    /// Run this with `sh -c`, as a program the agent started itself would be, and show its output.
    #[arg(long, value_name = "COMMAND")]
    pub sh: Option<String>,
    /// Show this environment variable.
    #[arg(long, value_name = "NAME")]
    pub env: Vec<String>,
    /// Print `ready`, then wait this many seconds (for a signal).
    #[arg(long, value_name = "SECONDS")]
    pub sleep: Option<u64>,
    /// Exit with this status.
    #[arg(long, default_value_t = 0)]
    pub exit: u8,
}

/// The process the in-process tools run in, as the tests need to see it: its namespaces,
/// what it can read and write, and whether it kept its terminal. The tools check paths
/// themselves before they touch one; this goes to the operating system directly, as a tool
/// would if that check were bypassed.
#[cfg(feature = "test-support")]
pub fn probe(args: &ProbeArgs) -> ExitCode {
    use std::io::IsTerminal;
    println!("agent: {}", summary());
    let first = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| {
                t.lines()
                    .next()
                    .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            })
            .unwrap_or_default()
    };
    println!("uid_map: {}", first("/proc/self/uid_map"));
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let nspid = status
        .lines()
        .find_map(|l| l.strip_prefix("NSpid:"))
        .unwrap_or("");
    println!(
        "nspid: {}",
        nspid.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    for key in ["CapEff", "NoNewPrivs"] {
        let value = status
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .unwrap_or("");
        println!("{}: {}", key.to_lowercase(), value.trim());
    }
    for ns in ["user", "mnt", "pid"] {
        let link = std::fs::read_link(format!("/proc/self/ns/{ns}"));
        println!(
            "ns_{ns}: {}",
            link.map_or(String::new(), |l| l.display().to_string())
        );
    }
    println!(
        "env: {}",
        std::env::var(codeforme_sandbox::CONFINED_ENV).unwrap_or_default()
    );
    println!(
        "tty: {} {} {}",
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal()
    );
    for name in &args.env {
        let value = std::env::var(name).unwrap_or_else(|_| "unset".into());
        println!("var {name}: {value}");
    }
    for dir in &args.list {
        match std::fs::read_dir(dir) {
            Ok(entries) => println!("list {}: {}", dir.display(), entries.count()),
            Err(e) => println!("list {}: error: {e}", dir.display()),
        }
    }
    for file in &args.write {
        match std::fs::write(file, "probe") {
            Ok(()) => println!("write {}: ok", file.display()),
            Err(e) => println!("write {}: error: {e}", file.display()),
        }
    }
    for file in &args.read {
        match std::fs::read_to_string(file) {
            Ok(t) => println!("read {}: ok {}", file.display(), t.trim()),
            Err(e) => println!("read {}: error: {e}", file.display()),
        }
    }
    for name in &args.abstract_socket {
        use std::os::linux::net::SocketAddrExt;
        let result = std::os::unix::net::SocketAddr::from_abstract_name(name)
            .and_then(|addr| std::os::unix::net::UnixStream::connect_addr(&addr));
        match result {
            Ok(_) => println!("abstract {name}: connected"),
            Err(e) => println!("abstract {name}: error: {e}"),
        }
    }
    if let Some(script) = &args.sh {
        match std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .output()
        {
            Ok(out) => println!(
                "sh: {}",
                String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).trim()
            ),
            Err(e) => println!("sh: cannot run: {e}"),
        }
    }
    if let Some(secs) = args.sleep {
        println!("ready");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }
    ExitCode::from(args.exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> Config {
        Config::parse(text).unwrap()
    }

    #[test]
    fn the_settings_decide_whether_the_agent_is_confined() {
        let skip = |text: &str| matches!(plan(&config(text)), Plan::Skip(_));
        assert_eq!(plan(&config("")), Plan::Confine { required: false });
        assert_eq!(
            plan(&config("sandbox = \"auto\"")),
            Plan::Confine { required: false }
        );
        assert_eq!(
            plan(&config("sandbox = \"namespace\"")),
            Plan::Confine { required: true }
        );
        assert!(skip("sandbox = \"landlock\""));
        assert!(skip("sandbox = \"off\""));
        assert!(skip("sandbox_agent = false"));
        // not confining wins over requiring the namespaces for commands
        assert_eq!(
            plan(&config("sandbox = \"namespace\"\nsandbox_agent = false")),
            Plan::Skip("sandbox_agent = false")
        );
        assert!(Config::parse("sandbox_agent = \"no\"").is_err());
    }

    #[test]
    fn only_a_user_namespace_of_its_own_counts_as_confined() {
        assert!(is_initial_uid_map("         0          0 4294967295\n"));
        assert!(!is_initial_uid_map("      1000       1000          1\n"));
        assert!(!is_initial_uid_map(""));
    }

    #[test]
    fn files_in_the_directories_the_sandbox_replaces_are_noticed() {
        assert_eq!(replaced_dir(Path::new("/tmp/c.toml")), Some("/tmp"));
        assert_eq!(
            replaced_dir(Path::new("/dev/shm/x/c.toml")),
            Some("/dev/shm")
        );
        assert_eq!(replaced_dir(Path::new("/tmpfoo/c.toml")), None);
        assert_eq!(replaced_dir(Path::new("/home/u/c.toml")), None);
    }

    #[test]
    fn the_summary_says_what_happened() {
        // nothing decided in a unit test
        assert_eq!(summary(), "not applicable");
        assert!(warnings(&Config::default()).is_empty());
    }
}
