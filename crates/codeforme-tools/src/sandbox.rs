//! Linux sandbox for the shell tool: a namespace backend where it works, Landlock where it
//! does not, and the choice between them.
//!
//! The namespace backend (see `codeforme-sandbox`) gives the command a read-only view of
//! the host with the workspace writable, `.git` read-only, a private `/tmp`, hidden secret
//! directories, its own PID namespace (nothing outlives the command) and optionally no
//! network. Landlock alone only restricts file writes: it cannot protect `.git`, shares
//! `/tmp` and the network, and a kernel without it runs commands unsandboxed.
//!
//! Neither is a defence against a determined attacker who can also use what is allowed:
//! the workspace itself, the network (unless switched off), the unix sockets of the host
//! that are not hidden (the session bus and agents are, other services are not) and
//! `sandbox_write_paths`.

use codeforme_sandbox::confine;
use codeforme_sandbox::launch::Helper;
use landlock::RulesetCreated;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Which backend `bash` and `lint` run under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Namespaces if they work here, else Landlock, else nothing (and say so).
    #[default]
    Auto,
    /// Namespaces or no command at all.
    Namespace,
    /// Restrict writes with Landlock where the kernel supports it.
    Landlock,
    Off,
}

/// Settings of the namespace backend beyond the mode and the paths.
#[derive(Debug, Clone)]
pub struct SandboxTuning {
    /// Size of the private `/tmp` (a tmpfs size such as `1G`); see
    /// [`codeforme_sandbox::spec::parse_tmp_size`].
    pub tmp_size: String,
    /// Paths to keep visible although they are, or lie below, a hidden path (for example a
    /// podman socket a build needs). Unresolved: they are resolved for every command.
    pub expose_paths: Vec<PathBuf>,
    /// Environment variables the sandboxed shell keeps although they would be removed as
    /// secrets (for example `GH_TOKEN`, for `gh`).
    pub keep_env: Vec<String>,
    /// Leave the workspace's `.git` writable in the namespace sandbox (the sandbox keeps it
    /// read-only by default, so the shell cannot plant hooks or rewrite the history).
    pub git_writable: bool,
}

impl Default for SandboxTuning {
    fn default() -> SandboxTuning {
        SandboxTuning {
            tmp_size: codeforme_sandbox::spec::DEFAULT_TMP_SIZE.to_string(),
            expose_paths: Vec::new(),
            keep_env: Vec::new(),
            git_writable: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub mode: SandboxMode,
    /// Extra writable directories (e.g. a cargo home).
    pub extra_write_paths: Vec<PathBuf>,
    /// Names of environment variables that hold secrets of the configuration (the
    /// `api_key_env` of each provider), which `lint` removes from the environment of the
    /// linters it starts, on top of its built-in list.
    pub scrub_env: Vec<String>,
    /// The program that acts as the namespace helper when started with the hidden argument:
    /// codeforme's own executable, held open. Without it the namespace backend is unavailable.
    pub helper: Option<Helper>,
    /// False gives commands an empty network namespace with only loopback.
    pub network: bool,
    /// Paths the namespace backend hides, on top of nothing: the caller supplies the whole
    /// list (the built-in secret directories and the configured ones). Not resolved: which
    /// of them exist, and where a symbolic link leads, is decided for every command, so a
    /// directory made later in the session is hidden from then on.
    pub hide_paths: Vec<PathBuf>,
    pub tuning: SandboxTuning,
    /// The namespace backend was found working and something relies on it (the permission
    /// engine allowed calls because of it): if it stops working, commands are refused
    /// instead of falling back to a weaker sandbox.
    pub namespace_pinned: bool,
}

impl Default for SandboxConfig {
    fn default() -> SandboxConfig {
        SandboxConfig {
            mode: SandboxMode::default(),
            extra_write_paths: Vec::new(),
            scrub_env: Vec::new(),
            helper: None,
            network: true,
            hide_paths: Vec::new(),
            tuning: SandboxTuning::default(),
            namespace_pinned: false,
        }
    }
}

/// What the namespace helper is to do, apart from the command.
#[derive(Debug, Clone)]
pub struct NamespacePlan {
    pub helper: Helper,
    pub write_paths: Vec<PathBuf>,
    /// Resolved for this command, see [`resolve_hide_and_expose`].
    pub hide_paths: Vec<PathBuf>,
    pub expose_paths: Vec<PathBuf>,
    pub network: bool,
    pub tmp_size: String,
    pub git_writable: bool,
}

/// Turn the wanted paths into the ones that exist now. A symbolic link is replaced by what
/// it points to, so the real path is the one that is hidden (the sandbox never follows a
/// link). A path that is exposed is not hidden, and neither is anything below an exposed
/// directory; an exposed path inside a hidden one is left for the sandbox to bind back.
pub fn resolve_hide_and_expose(
    hide: &[PathBuf],
    expose: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    fn existing(wanted: &[PathBuf]) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for p in wanted {
            if let Ok(real) = p.canonicalize()
                && !out.contains(&real)
            {
                out.push(real);
            }
        }
        out
    }
    let expose = existing(expose);
    let hide = existing(hide)
        .into_iter()
        .filter(|h| !expose.iter().any(|e| h.starts_with(e)))
        .collect();
    (hide, expose)
}

/// A sandbox ready to be applied to a child process.
pub enum Prepared {
    Off,
    /// No backend works; the reason is shown to the model.
    Unavailable(String),
    /// Landlock, with a note to show when it is a fallback from the namespace backend.
    Enforced(Box<RulesetCreated>, Option<String>),
    Namespace(NamespacePlan),
    /// `sandbox = "namespace"` and it does not work: the command must not run.
    Refused(String),
}

/// Whether the namespace backend works with this helper; asked once per helper and process
/// (the answer is the same until the system changes), by running it on a request that does
/// nothing but set the namespaces up.
fn namespace_probe(helper: &Helper) -> Result<(), String> {
    type Cache = HashMap<(u64, u64), Result<(), String>>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    let id = helper
        .identity()
        .map_err(|e| format!("cannot examine the helper: {e}"))?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(HashMap::new)
        .entry(id)
        .or_insert_with(|| codeforme_sandbox::launch::probe(helper))
        .clone()
}

fn namespace_plan(config: &SandboxConfig) -> Result<NamespacePlan, String> {
    let helper = config.helper.as_ref().ok_or_else(|| {
        "this build has no helper to start the namespace sandbox with".to_string()
    })?;
    namespace_probe(helper)?;
    // The resolver's varlink socket answers DNS queries for the host: a command with no
    // network must not be able to look names up (or send data in them) through it, and
    // name resolution is of no use there anyway.
    let expose: Vec<PathBuf> = config
        .tuning
        .expose_paths
        .iter()
        .filter(|p| config.network || !is_resolver_runtime(p))
        .cloned()
        .collect();
    // The same goes for the other host daemons that resolve names for their clients over a
    // pathname socket: nscd (hosts cache), avahi (mDNS) and sssd's pipes. With the network
    // on they are what makes lookups work, so they are hidden only without it.
    let mut hide = config.hide_paths.clone();
    if !config.network {
        hide.extend(NO_NETWORK_HIDDEN.iter().map(PathBuf::from));
    }
    let (hide_paths, expose_paths) = resolve_hide_and_expose(&hide, &expose);
    Ok(NamespacePlan {
        helper: helper.clone(),
        write_paths: config.extra_write_paths.clone(),
        hide_paths,
        expose_paths,
        network: config.network,
        tmp_size: config.tuning.tmp_size.clone(),
        git_writable: config.tuning.git_writable,
    })
}

/// The directory of systemd-resolved's sockets, which is exposed only while the network is.
pub const RESOLVER_RUNTIME_DIR: &str = "/run/systemd/resolve";

fn is_resolver_runtime(path: &Path) -> bool {
    path.starts_with(RESOLVER_RUNTIME_DIR)
}

/// Sockets of host daemons that answer name lookups, hidden while the network is off so
/// that "no network" also means no way to send data out in a query.
pub const NO_NETWORK_HIDDEN: &[&str] = &["/run/nscd", "/run/avahi-daemon", "/var/lib/sss/pipes"];

/// The refusal for a pinned backend that no longer works.
fn pinned_refusal(why: &str) -> String {
    format!(
        "the namespace sandbox stopped working during this session ({why}), so the command was refused instead of running under a weaker sandbox; it was allowed to run unasked because of the namespaces. Restart codeforme once namespaces work again"
    )
}

/// The refusal for `sandbox = "namespace"` where the backend does not work.
fn refusal(why: &str) -> String {
    format!(
        "the namespace sandbox is not available ({why}); set sandbox = \"landlock\" to restrict file writes only, or sandbox = \"off\" to run commands unsandboxed"
    )
}

/// Choose and prepare the backend for a command in `workspace`. Allocation and error
/// handling happen here, in the parent; only [`apply_in_child`] runs after `fork`.
pub fn prepare(config: &SandboxConfig, workspace: &Path) -> Prepared {
    match config.mode {
        SandboxMode::Off => Prepared::Off,
        SandboxMode::Landlock => prepare_landlock(config, workspace),
        SandboxMode::Namespace => match namespace_plan(config) {
            Ok(plan) => Prepared::Namespace(plan),
            Err(why) => Prepared::Refused(refusal(&why)),
        },
        SandboxMode::Auto => match namespace_plan(config) {
            Ok(plan) => Prepared::Namespace(plan),
            Err(why) if config.namespace_pinned => Prepared::Refused(pinned_refusal(&why)),
            Err(why) => match prepare_landlock(config, workspace) {
                Prepared::Enforced(r, _) => Prepared::Enforced(
                    r,
                    Some(format!(
                        "namespaces are unavailable ({why}); using Landlock, which leaves .git writable and /tmp and the network shared"
                    )),
                ),
                Prepared::Unavailable(landlock) => {
                    Prepared::Unavailable(format!("neither namespaces ({why}) nor {landlock}"))
                }
                other => other,
            },
        },
    }
}

/// Landlock only: the `landlock` mode and the fallback of `auto`. `Off` stays off.
pub fn prepare_landlock(config: &SandboxConfig, workspace: &Path) -> Prepared {
    if config.mode == SandboxMode::Off {
        return Prepared::Off;
    }
    // Insist that the kernel really supports Landlock before pretending to sandbox.
    if let Err(e) = confine::available() {
        return Prepared::Unavailable(format!("Landlock is not available on this system ({e})"));
    }
    match confine::build(workspace, &config.extra_write_paths) {
        Ok(r) => Prepared::Enforced(Box::new(r), None),
        Err(e) => Prepared::Unavailable(format!("could not build the sandbox ({e})")),
    }
}

pub use confine::{RESTRICT_FAILED_ERRNO, apply_in_child};

/// True when Landlock can be used here (for tests and diagnostics).
pub fn supported() -> bool {
    matches!(
        prepare_landlock(&SandboxConfig::default(), Path::new("/")),
        Prepared::Enforced(..)
    )
}

/// True when the namespace backend works with `helper` here (for tests and diagnostics).
pub fn namespaces_supported(helper: &Helper) -> bool {
    namespace_probe(helper).is_ok()
}

/// The backend commands run under, as [`prepare`] settled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Off,
    Namespace,
    Landlock,
    /// No backend works and commands would run unrestricted.
    Unavailable,
    /// `sandbox = "namespace"` without a working namespace backend: commands do not run.
    Refused,
}

/// Which backend is active, for the log and for what the user is told at start-up.
pub struct BackendReport {
    /// Which backend commands will really run under, for decisions that depend on it.
    pub kind: BackendKind,
    /// One line: `namespace (...)`, `landlock`, `off`, ...
    pub summary: String,
    /// Something the user must see: a fallback, a missing protection, a refusal.
    pub warning: Option<String>,
}

pub fn backend_report(config: &SandboxConfig, workspace: &Path) -> BackendReport {
    let net = if config.network {
        "network shared"
    } else {
        "no network"
    };
    match prepare(config, workspace) {
        Prepared::Off => BackendReport {
            kind: BackendKind::Off,
            summary: "off".into(),
            warning: None,
        },
        Prepared::Namespace(_) => BackendReport {
            kind: BackendKind::Namespace,
            summary: format!(
                "namespace (user, mount, PID; read-only host, {git}, private /tmp; {net})",
                git = if config.tuning.git_writable {
                    ".git writable"
                } else {
                    ".git read-only"
                }
            ),
            warning: None,
        },
        Prepared::Enforced(_, note) => BackendReport {
            kind: BackendKind::Landlock,
            summary: "landlock (file writes only)".into(),
            warning: note.map(|n| format!("sandbox: {n}")),
        },
        Prepared::Unavailable(why) => BackendReport {
            kind: BackendKind::Unavailable,
            summary: "none".into(),
            warning: Some(format!(
                "sandbox: {why}; shell commands run WITHOUT write restrictions"
            )),
        },
        Prepared::Refused(msg) => BackendReport {
            kind: BackendKind::Refused,
            summary: "refused".into(),
            warning: Some(msg),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(mode: SandboxMode, helper: Option<&str>) -> SandboxConfig {
        SandboxConfig {
            mode,
            helper: helper.map(|p| Helper::open(Path::new(p)).unwrap()),
            ..SandboxConfig::default()
        }
    }

    /// A program that exists but is not a helper: it ends with status 1.
    const NOT_A_HELPER: &str = "/bin/false";

    #[test]
    fn hidden_paths_are_resolved_when_asked_and_exposed_ones_stay_visible() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b, run, sock) = (
            root.join("a"),
            root.join("b"),
            root.join("run"),
            root.join("run/s.sock"),
        );
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir(&a).unwrap();
        std::fs::write(&sock, "").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let hide = vec![
            a.clone(),
            link.clone(), // the same directory by another name
            b.clone(),    // does not exist yet
            run.clone(),
            sock.clone(),
        ];
        let (hidden, exposed) = resolve_hide_and_expose(&hide, &[]);
        assert_eq!(hidden, [a.clone(), run.clone(), sock.clone()]);
        assert!(exposed.is_empty());
        // made later in the session: hidden from then on
        std::fs::create_dir(&b).unwrap();
        let (hidden, _) = resolve_hide_and_expose(&hide, &[]);
        assert_eq!(hidden, [a.clone(), b.clone(), run.clone(), sock.clone()]);
        // an exposed socket inside a hidden directory is kept for the sandbox to bind back;
        // an exposed path that is itself hidden, or holds hidden ones, is not hidden
        let (hidden, exposed) = resolve_hide_and_expose(&hide, &[sock.clone(), root.join("nope")]);
        assert_eq!(exposed, std::slice::from_ref(&sock));
        assert!(
            hidden.contains(&run) && !hidden.contains(&sock),
            "{hidden:?}"
        );
        let (hidden, _) = resolve_hide_and_expose(&hide, std::slice::from_ref(&run));
        assert_eq!(hidden, [a, root.join("b")]);
    }

    #[test]
    fn modes_are_parsed_from_their_config_names() {
        #[derive(Deserialize)]
        struct Wrap {
            mode: SandboxMode,
        }
        for (name, want) in [
            ("auto", SandboxMode::Auto),
            ("namespace", SandboxMode::Namespace),
            ("landlock", SandboxMode::Landlock),
            ("off", SandboxMode::Off),
        ] {
            let w: Wrap = toml::from_str(&format!("mode = \"{name}\"")).unwrap();
            assert_eq!(w.mode, want, "{name}");
        }
        assert!(toml::from_str::<Wrap>("mode = \"docker\"").is_err());
        assert_eq!(SandboxMode::default(), SandboxMode::Auto);
        assert!(
            SandboxConfig::default().network,
            "the network is allowed by default"
        );
    }

    #[test]
    fn off_stays_off_and_needs_no_helper() {
        let p = prepare(&config(SandboxMode::Off, None), Path::new("/tmp"));
        assert!(matches!(p, Prepared::Off));
    }

    #[test]
    fn the_namespace_mode_refuses_when_it_cannot_work() {
        for helper in [None, Some(NOT_A_HELPER)] {
            let p = prepare(&config(SandboxMode::Namespace, helper), Path::new("/tmp"));
            let Prepared::Refused(msg) = p else {
                panic!("expected a refusal")
            };
            assert!(
                msg.contains("namespace sandbox is not available")
                    && msg.contains("sandbox = \"landlock\"")
                    && msg.contains("sandbox = \"off\""),
                "{msg}"
            );
        }
    }

    #[test]
    fn auto_falls_back_to_landlock_with_a_visible_note() {
        if !supported() {
            eprintln!("SKIP: Landlock is not available here");
            return;
        }
        for helper in [None, Some(NOT_A_HELPER)] {
            let p = prepare(&config(SandboxMode::Auto, helper), Path::new("/tmp"));
            let Prepared::Enforced(_, Some(note)) = p else {
                panic!("expected Landlock with a note")
            };
            assert!(
                note.contains("namespaces are unavailable") && note.contains(".git writable"),
                "{note}"
            );
        }
    }

    #[test]
    fn the_landlock_mode_has_no_fallback_note() {
        if !supported() {
            eprintln!("SKIP: Landlock is not available here");
            return;
        }
        let p = prepare(
            &config(SandboxMode::Landlock, Some(NOT_A_HELPER)),
            Path::new("/tmp"),
        );
        assert!(matches!(p, Prepared::Enforced(_, None)));
    }

    #[test]
    fn the_backend_report_names_the_backend_and_warns_about_a_fallback() {
        let r = backend_report(&config(SandboxMode::Off, None), Path::new("/tmp"));
        assert_eq!(r.kind, BackendKind::Off);
        assert_eq!((r.summary.as_str(), r.warning), ("off", None));
        let r = backend_report(&config(SandboxMode::Namespace, None), Path::new("/tmp"));
        assert_eq!(
            (r.kind, r.summary.as_str()),
            (BackendKind::Refused, "refused")
        );
        assert!(r.warning.unwrap().contains("not available"));
        if supported() {
            let r = backend_report(&config(SandboxMode::Auto, None), Path::new("/tmp"));
            assert_eq!(r.kind, BackendKind::Landlock);
            assert!(r.summary.starts_with("landlock"));
            assert!(
                r.warning
                    .unwrap()
                    .starts_with("sandbox: namespaces are unavailable")
            );
        }
    }
}
