//! `$XDG_CONFIG_HOME/codeforme/config.toml`.

use crate::webconf::WebSection;
use anyhow::{Context, Result, bail};
use codeforme_core::{CompactionConfig, DEFAULT_COMPACT_THRESHOLD_PCT, DEFAULT_KEEP_TURNS};
use codeforme_perm::PermissionsConfig;
use codeforme_providers::anthropic::{self, AnthropicConfig, Effort};
use codeforme_providers::{AnthropicProvider, OpenAiCompatConfig, OpenAiCompatProvider, Provider};
use codeforme_sandbox::spec::parse_tmp_size;
use codeforme_tools::{LspConfig, LspServerEntry, SandboxMode, SandboxTuning, WebSettings};
use codeforme_usage::{ModelPrice, PricingTable};
use directories::ProjectDirs;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const CONFIG_FILE: &str = "config.toml";
pub const PROVIDER_ANTHROPIC: &str = "anthropic";
pub const PROVIDER_OPENAI: &str = "openai";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Anthropic,
    OpenaiCompat,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderEntry {
    /// Defaults to `anthropic` / `openai_compat` for entries named like the built-ins,
    /// and to `openai_compat` otherwise.
    pub kind: Option<ProviderKind>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub default_model: Option<String>,
    /// Anthropic only.
    pub server_side_fallback: Option<bool>,
    /// OpenAI-compatible only; e.g. `max_completion_tokens`.
    pub max_tokens_param: Option<String>,
}

/// `[models."id"]`: facts about a model that the built-in data lacks or gets wrong.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// Maximum prompt size in tokens; enables the context meter in the TUI.
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub effort: Option<String>,
    /// Session budget cap in USD.
    pub budget_usd: Option<f64>,
    pub max_iterations: Option<usize>,
    pub max_tokens: Option<u32>,
    /// Compact the conversation by itself near the context window (default true).
    pub auto_compact: Option<bool>,
    /// Share of the context window, in percent, at which that happens (default 80).
    pub compact_threshold_pct: Option<f64>,
    /// Latest user prompts that stay verbatim when compacting (default 2).
    pub compact_keep_turns: Option<usize>,
    /// `[permissions]`: default action and rules for tool calls.
    #[serde(default)]
    pub permissions: PermissionsConfig,
    /// Shell sandbox: `"auto"` (default: namespaces if usable, else Landlock, else none),
    /// `"namespace"` (required), `"landlock"` or `"off"`.
    #[serde(default)]
    pub sandbox: SandboxMode,
    /// Extra directories the sandboxed shell may write to (e.g. `~/.cargo`).
    #[serde(default)]
    pub sandbox_write_paths: Vec<PathBuf>,
    /// Whether sandboxed commands have network access (default true). False gives them an
    /// empty network namespace with only loopback; the namespace backend only.
    pub sandbox_network: Option<bool>,
    /// Extra paths the namespace backend hides from the shell, on top of the built-in
    /// secret directories (see [`BUILTIN_HIDDEN_IN_HOME`]). `~/` is the home directory.
    #[serde(default)]
    pub sandbox_hide_paths: Vec<PathBuf>,
    /// Leave the workspace's `.git` writable in the namespace sandbox (default false: it is
    /// read-only there, so commands that write to it, such as `git commit`, fail and the
    /// model is told to ask the user to run them).
    pub sandbox_git_writable: Option<bool>,
    /// Size of the sandbox's private `/tmp`, a tmpfs size such as `"512m"` or `"2G"`
    /// (default 1G). It counts against memory as it fills; there is no other memory limit.
    pub sandbox_tmp_size: Option<String>,
    /// Paths to keep visible to the sandboxed shell although they are, or lie inside, one of
    /// the hidden paths (for example a podman socket a build needs:
    /// `"/run/user/1000/podman/podman.sock"`). `~/` is the home directory. Whatever is
    /// exposed is reachable from the shell, so expose only what it must use.
    #[serde(default)]
    pub sandbox_expose_paths: Vec<PathBuf>,
    /// Environment variables the sandboxed shell keeps although they are removed as secrets
    /// (provider keys, `SSH_AUTH_SOCK`, `GH_TOKEN`, cloud and registry tokens, and so on): for
    /// example `["GH_TOKEN"]` to let `gh` work. `lint` and the language servers never get them.
    #[serde(default)]
    pub sandbox_keep_env: Vec<String>,
    /// Confine the agent process itself, not only the commands it runs (default true): it is
    /// started again inside the namespace sandbox, so that the file tools, the web tools and
    /// the git tools are held to the same view of the host. Follows `sandbox`: only `"auto"`
    /// and `"namespace"` confine it.
    pub sandbox_agent: Option<bool>,
    /// `[lsp.<name>]`: changes to the built-in language servers (rust-analyzer, pyright,
    /// pylsp, typescript-language-server, gopls, clangd) and new ones.
    #[serde(default)]
    pub lsp: BTreeMap<String, LspServerEntry>,
    /// Timeout of each language server request in seconds (default 30).
    pub lsp_timeout_secs: Option<u64>,
    /// How long a language server query waits for indexing to finish, in seconds (default 15).
    pub lsp_index_wait_secs: Option<u64>,
    /// `[web]` and `[web.search]`: the `web_fetch` and `web_search` tools.
    #[serde(default)]
    pub web: WebSection,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderEntry>,
    /// Price overrides, USD per MTok, keyed by model id.
    #[serde(default)]
    pub pricing: BTreeMap<String, ModelPrice>,
    /// Model facts such as the context window, keyed by model id.
    #[serde(default)]
    pub models: BTreeMap<String, ModelEntry>,
}

/// The directories codeforme itself uses, which the agent process needs and the commands it
/// runs must not see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnDirs {
    /// Settings: only read.
    pub config: PathBuf,
    /// Sessions, undo checkpoints and the usage ledger.
    pub data: PathBuf,
    /// The TUI log.
    pub state: PathBuf,
    /// The web cache and the advisory database.
    pub cache: PathBuf,
}

impl OwnDirs {
    pub fn locate() -> Option<OwnDirs> {
        let d = ProjectDirs::from("", "", "codeforme")?;
        Some(OwnDirs {
            config: d.config_dir().to_path_buf(),
            data: d.data_dir().to_path_buf(),
            state: d
                .state_dir()
                .map_or_else(|| d.data_dir().to_path_buf(), Path::to_path_buf),
            cache: d.cache_dir().to_path_buf(),
        })
    }

    /// The ones that are written.
    pub fn writable(&self) -> [&Path; 3] {
        [&self.data, &self.state, &self.cache]
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    ProjectDirs::from("", "", "codeforme").map(|d| d.config_dir().join(CONFIG_FILE))
}

/// Directories (relative to the home directory) that hold credentials; the namespace sandbox
/// hides them from shell commands.
pub const BUILTIN_HIDDEN_IN_HOME: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".netrc",
    ".password-store",
    ".config/gh",
    ".git-credentials",
    ".npmrc",
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".pypirc",
    ".config/rclone",
    ".local/share/keyrings",
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    // The addresses of the input method bus (IBus): a command that reads one can open an
    // input context and see, or inject, the keystrokes of the session.
    ".cache/ibus",
    ".config/ibus/bus",
];

/// Host services reachable through unix sockets that the namespace sandbox hides: the
/// container engines and libvirt (each can start a privileged container or VM that mounts
/// anything), everything of systemd's runtime directory (the manager's private socket, from
/// which `systemd-run` starts units outside the sandbox, and the varlink services of
/// `io.systemd.*`; two of its directories come back, see [`BUILTIN_EXPOSED_RUNTIME`]), the
/// system D-Bus (polkit, systemd, NetworkManager and the like are all reached through it)
/// and the credential brokers of Kerberos (`gssproxy`, the KCM cache). The user's runtime
/// directory, which holds the session bus and the agents' sockets, is hidden too (see
/// [`runtime_dir`]), and so are the `gssproxy*.sock` sockets found in `/run`
/// (see [`gssproxy_sockets`]).
pub const BUILTIN_HIDDEN_RUNTIME: &[&str] = &[
    "/run/docker.sock",
    "/var/run/docker.sock",
    "/run/podman",
    "/run/libvirt",
    "/run/systemd",
    "/run/dbus/system_bus_socket",
    "/run/gssproxy.sock",
    "/run/gssproxy.default.sock",
    "/run/.heim_org.h5l.kcm-socket",
];

/// What is kept visible inside [`BUILTIN_HIDDEN_RUNTIME`]: the resolver's files (`/etc/resolv.conf`
/// is usually a link to `/run/systemd/resolve/stub-resolv.conf`, and without it no name
/// resolves), the journal's sockets (programs log through them) and `/run/systemd/system`,
/// the directory whose existence is how `sd_booted()` tells a systemd system (without it
/// libsystemd users take the machine for a non-systemd one).
pub const BUILTIN_EXPOSED_RUNTIME: &[&str] = &[
    "/run/systemd/resolve",
    "/run/systemd/journal",
    "/run/systemd/system",
];

/// Where the Kerberos credential broker puts its sockets, and how the files are named.
const GSSPROXY_DIR: &str = "/run";
const GSSPROXY_PREFIX: &str = "gssproxy";
const GSSPROXY_SUFFIX: &str = ".sock";

/// The `gssproxy*.sock` sockets in `dir`: one per configured service, named by its
/// configuration, so the two usual names are not the whole set.
fn gssproxy_sockets(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with(GSSPROXY_PREFIX) && name.ends_with(GSSPROXY_SUFFIX)
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// The user's runtime directory: `$XDG_RUNTIME_DIR` if it is set to an absolute path, else
/// the place systemd makes it, `/run/user/<uid>`.
fn runtime_dir(env: Option<std::ffi::OsString>, uid: u32) -> PathBuf {
    env.map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")))
}

/// `~` and `~/x` are the home directory; anything else is returned as it is.
fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(h)) => h.join(rest),
        _ => path.to_path_buf(),
    }
}

impl Config {
    /// Whether the agent process itself is confined when the namespace sandbox is in use
    /// (default true).
    pub fn sandbox_agent(&self) -> bool {
        self.sandbox_agent.unwrap_or(true)
    }

    /// Whether sandboxed shell commands may use the network (default true).
    pub fn sandbox_network(&self) -> bool {
        self.sandbox_network.unwrap_or(true)
    }

    /// The settings of the namespace backend, checked.
    pub fn sandbox_tuning(&self) -> Result<SandboxTuning> {
        let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
        let mut tuning = SandboxTuning {
            expose_paths: self
                .sandbox_expose_paths
                .iter()
                .map(|p| expand_home(p, home.as_deref()))
                .chain(BUILTIN_EXPOSED_RUNTIME.iter().map(PathBuf::from))
                .collect(),
            keep_env: self.sandbox_keep_env.clone(),
            git_writable: self.sandbox_git_writable.unwrap_or(false),
            ..SandboxTuning::default()
        };
        if let Some(size) = &self.sandbox_tmp_size {
            tuning.tmp_size = parse_tmp_size(size)
                .map_err(anyhow::Error::msg)
                .context("invalid sandbox_tmp_size")?;
        }
        Ok(tuning)
    }

    /// Every path the namespace sandbox is to hide: the built-in credential directories of
    /// the home directory, the host sockets of [`BUILTIN_HIDDEN_RUNTIME`], the user's
    /// runtime directory (taken from the environment now, at start-up, before the model can
    /// change anything), the configured ones, and the directories of codeforme itself that
    /// hold its settings and sessions. Which of them exist is decided for every command
    /// (see `SandboxConfig::hide_paths`).
    pub fn sandbox_hide_paths(&self) -> Vec<PathBuf> {
        self.hide_paths(true)
    }

    /// The same for the agent process itself, which needs its own directories: without
    /// those of codeforme.
    pub fn agent_hide_paths(&self) -> Vec<PathBuf> {
        self.hide_paths(false)
    }

    fn hide_paths(&self, codeforme_dirs: bool) -> Vec<PathBuf> {
        let dirs = ProjectDirs::from("", "", "codeforme").filter(|_| codeforme_dirs);
        let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
        let mut wanted: Vec<PathBuf> = home
            .iter()
            .flat_map(|h| BUILTIN_HIDDEN_IN_HOME.iter().map(|p| h.join(p)))
            .collect();
        wanted.extend(BUILTIN_HIDDEN_RUNTIME.iter().map(PathBuf::from));
        wanted.extend(gssproxy_sockets(Path::new(GSSPROXY_DIR)));
        // SAFETY: getuid has no failure mode and no arguments.
        let uid = unsafe { libc::getuid() };
        wanted.push(runtime_dir(std::env::var_os("XDG_RUNTIME_DIR"), uid));
        wanted.extend(
            self.sandbox_hide_paths
                .iter()
                .map(|p| expand_home(p, home.as_deref())),
        );
        if let Some(d) = &dirs {
            wanted.extend([d.config_dir().to_path_buf(), d.data_dir().to_path_buf()]);
            wanted.extend(d.state_dir().map(Path::to_path_buf));
        }
        wanted
    }

    /// The environment variables the configured providers read their API keys from.
    pub fn secret_env_names(&self) -> Vec<String> {
        self.providers
            .values()
            .filter_map(|p| p.api_key_env.clone())
            .chain(self.web.secret_env_name())
            .collect()
    }

    /// Load from `path` (or the default location); a missing default file is fine,
    /// a missing explicit one is an error.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        let (path, required) = match explicit {
            Some(p) => (p.to_path_buf(), true),
            None => match default_config_path() {
                Some(p) => (p, false),
                None => return Ok(Config::default()),
            },
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text)
                .with_context(|| format!("invalid config file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => {
                Ok(Config::default())
            }
            Err(e) => Err(e).with_context(|| format!("cannot read config file {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text)?;
        config.lsp_config()?;
        config.web_settings()?;
        config.sandbox_tuning()?;
        Ok(config)
    }

    /// The language server settings, checked: a new server needs a command and extensions.
    pub fn lsp_config(&self) -> Result<LspConfig> {
        for (name, v) in [
            ("lsp_timeout_secs", self.lsp_timeout_secs),
            ("lsp_index_wait_secs", self.lsp_index_wait_secs),
        ] {
            if v == Some(0) {
                bail!("{name} must be at least 1");
            }
        }
        let config = LspConfig {
            servers: self.lsp.clone(),
            timeout_secs: self.lsp_timeout_secs,
            index_wait_secs: self.lsp_index_wait_secs,
        };
        config.specs().map_err(anyhow::Error::msg)?;
        Ok(config)
    }

    /// The web tool settings, checked.
    pub fn web_settings(&self) -> Result<WebSettings> {
        self.web.settings()
    }

    /// The built-in prices and context windows with this config's overrides applied.
    pub fn pricing_table(&self) -> PricingTable {
        let mut table = PricingTable::builtin();
        table.extend(self.pricing.clone());
        table.extend_context_windows(
            self.models
                .iter()
                .filter_map(|(m, e)| Some((m.clone(), e.context_window?))),
        );
        table
    }

    /// When and how the conversation is compacted.
    pub fn compaction(&self) -> Result<CompactionConfig> {
        let pct = self
            .compact_threshold_pct
            .unwrap_or(DEFAULT_COMPACT_THRESHOLD_PCT);
        if !(pct > 0.0 && pct <= 100.0) {
            bail!("compact_threshold_pct must be above 0 and at most 100, got {pct}");
        }
        let keep_turns = self.compact_keep_turns.unwrap_or(DEFAULT_KEEP_TURNS);
        if keep_turns == 0 {
            bail!("compact_keep_turns must be at least 1");
        }
        Ok(CompactionConfig {
            auto_threshold_pct: self.auto_compact.unwrap_or(true).then_some(pct),
            keep_turns,
        })
    }

    pub fn effort(&self) -> Result<Option<Effort>> {
        self.effort
            .as_deref()
            .map(|e| e.parse::<Effort>().map_err(anyhow::Error::msg))
            .transpose()
    }
}

/// A constructed provider plus the model to use if none was requested.
pub struct ResolvedProvider {
    pub provider: Arc<dyn Provider>,
    pub name: String,
    pub default_model: Option<String>,
    /// The provider acts on the reasoning effort (only Anthropic does).
    pub uses_effort: bool,
}

pub fn resolve_provider(
    config: &Config,
    requested: Option<&str>,
    effort: Effort,
) -> Result<ResolvedProvider> {
    let name = requested
        .or(config.default_provider.as_deref())
        .unwrap_or(PROVIDER_ANTHROPIC)
        .to_string();
    let entry = config.providers.get(&name).cloned();
    let builtin = matches!(name.as_str(), PROVIDER_ANTHROPIC | PROVIDER_OPENAI);
    if entry.is_none() && !builtin {
        let known: Vec<&str> = [PROVIDER_ANTHROPIC, PROVIDER_OPENAI]
            .into_iter()
            .chain(config.providers.keys().map(String::as_str))
            .collect();
        bail!(
            "unknown provider `{name}`; known providers: {} (define more under [providers.<name>] in the config file)",
            known.join(", ")
        );
    }
    let entry = entry.unwrap_or_default();
    let kind = entry.kind.unwrap_or(if name == PROVIDER_ANTHROPIC {
        ProviderKind::Anthropic
    } else {
        ProviderKind::OpenaiCompat
    });

    let mut default_model = entry.default_model.clone();
    let provider: Arc<dyn Provider> = match kind {
        ProviderKind::Anthropic => {
            let mut cfg = AnthropicConfig {
                effort,
                ..Default::default()
            };
            if let Some(u) = &entry.base_url {
                cfg.base_url = u.clone();
            }
            if let Some(e) = &entry.api_key_env {
                cfg.api_key_env = e.clone();
            }
            if let Some(f) = entry.server_side_fallback {
                cfg.server_side_fallback = f;
            }
            Arc::new(AnthropicProvider::new(cfg)?)
        }
        ProviderKind::OpenaiCompat => {
            let mut cfg = if name == PROVIDER_OPENAI {
                OpenAiCompatConfig::openai()
            } else {
                let Some(url) = &entry.base_url else {
                    bail!("provider `{name}` needs `base_url` in [providers.{name}]");
                };
                OpenAiCompatConfig::custom(&name, url)
            };
            if let Some(u) = &entry.base_url {
                cfg.base_url = u.clone();
            }
            if entry.api_key_env.is_some() {
                cfg.api_key_env = entry.api_key_env.clone();
            }
            if let Some(p) = &entry.max_tokens_param {
                cfg.max_tokens_param = p.clone();
            }
            Arc::new(OpenAiCompatProvider::new(cfg)?)
        }
    };
    // The config-wide default model only applies to the config-wide default provider.
    if default_model.is_none()
        && name
            == config
                .default_provider
                .as_deref()
                .unwrap_or(PROVIDER_ANTHROPIC)
    {
        default_model = config.default_model.clone();
    }
    if default_model.is_none() && kind == ProviderKind::Anthropic {
        default_model = Some(anthropic::DEFAULT_MODEL.to_string());
    }
    Ok(ResolvedProvider {
        provider,
        name,
        default_model,
        uses_effort: kind == ProviderKind::Anthropic,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
default_provider = "groq"
default_model = "llama-3.3-70b"
effort = "xhigh"
budget_usd = 2.5

[providers.groq]
kind = "openai_compat"
base_url = "https://api.groq.com/openai/v1"
api_key_env = "CODEFORME_TEST_GROQ_KEY_UNSET"

[providers.ollama]
base_url = "http://localhost:11434/v1"
default_model = "qwen3-coder"

[pricing."llama-3.3-70b"]
input = 0.59
output = 0.79
cache_read = 0.0
"#;

    #[test]
    fn parses_sample() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.budget_usd, Some(2.5));
        assert_eq!(c.effort().unwrap(), Some(Effort::Xhigh));
        assert_eq!(c.providers.len(), 2);
        assert_eq!(c.pricing["llama-3.3-70b"].output, 0.79);
    }

    #[test]
    fn model_context_window_overrides_the_builtin_data() {
        let c = Config::parse(
            r#"
            [models."qwen3-coder"]
            context_window = 262144
            [models."claude-opus-5-5"]
            context_window = 200000
            "#,
        )
        .unwrap();
        let t = c.pricing_table();
        assert_eq!(t.context_window("qwen3-coder"), Some(262_144));
        assert_eq!(t.context_window("claude-opus-5-5"), Some(200_000));
        assert_eq!(t.context_window("claude-sonnet-5-5"), Some(1_000_000));
        assert!(t.get("claude-opus-5-5").is_some(), "prices stay");
        assert!(Config::parse("[models.x]\nbogus = 1").is_err());
        assert_eq!(
            Config::default().pricing_table().context_window("nope"),
            None
        );
    }

    #[test]
    fn parses_the_auto_mode_settings() {
        use codeforme_perm::auto::{ApprovalMode, SlotConfig};
        let c = Config::parse(
            r#"
            [permissions]
            mode = "auto"
            [permissions.classifier]
            provider = "local"
            model = "judge"
            stage2_max_tokens = 2048
            [permissions.policy.block_rules]
            extend = ["a"]
            [permissions.policy.environment]
            replace = ["b"]
            "#,
        )
        .unwrap();
        let p = &c.permissions;
        assert_eq!(p.mode, ApprovalMode::Auto);
        assert_eq!(p.classifier.provider.as_deref(), Some("local"));
        assert_eq!(p.classifier.stage2_max_tokens, Some(2048));
        assert_eq!(
            p.policy.block_rules,
            SlotConfig {
                extend: vec!["a".into()],
                replace: None
            }
        );
        assert_eq!(p.policy.environment.replace, Some(vec!["b".to_string()]));
        assert_eq!(Config::default().permissions.mode, ApprovalMode::Default);
        for bad in [
            "[permissions.classifier]\nmodle = \"x\"",
            "[permissions.policy]\nblock = []",
            "[permissions.policy.block_rules]\nadd = [\"x\"]",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_permissions_and_sandbox() {
        let c = Config::parse(
            r#"
            sandbox = "off"
            sandbox_write_paths = ["/home/u/.cargo"]
            [permissions]
            default = "ask"
            [[permissions.rules]]
            tool = "bash"
            pattern = "cargo *"
            action = "allow"
            [[permissions.rules]]
            tool = "edit"
            pattern = "src/**"
            action = "allow"
            "#,
        )
        .unwrap();
        assert_eq!(c.sandbox, SandboxMode::Off);
        assert_eq!(c.permissions.rules.len(), 2);
        assert!(c.permissions.trust_containment, "on unless switched off");
        let off = Config::parse("[permissions]\ntrust_containment = false").unwrap();
        assert!(!off.permissions.trust_containment);
        assert_eq!(c.permissions.rules[0].pattern.as_deref(), Some("cargo *"));
        assert_eq!(Config::default().sandbox, SandboxMode::Auto);
        for bad in [
            "sandbox = \"docker\"",
            "[permissions]\ndefault = \"maybe\"",
            "[[permissions.rules]]\ntool = \"bash\"",
            "[permissions]\nbogus = 1",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_sandbox_mode_and_the_network_setting_are_parsed() {
        for (name, want) in [
            ("auto", SandboxMode::Auto),
            ("namespace", SandboxMode::Namespace),
            ("landlock", SandboxMode::Landlock),
            ("off", SandboxMode::Off),
        ] {
            let c = Config::parse(&format!("sandbox = \"{name}\"")).unwrap();
            assert_eq!(c.sandbox, want, "{name}");
        }
        assert!(
            Config::default().sandbox_network(),
            "network allowed by default"
        );
        let c = Config::parse("sandbox_network = false").unwrap();
        assert!(!c.sandbox_network());
        assert!(Config::parse("sandbox_network = \"no\"").is_err());
    }

    #[test]
    fn the_tmp_size_is_checked_and_defaults_to_one_gibibyte() {
        assert_eq!(Config::default().sandbox_tuning().unwrap().tmp_size, "1G");
        let c = Config::parse("sandbox_tmp_size = \"2g\"").unwrap();
        assert_eq!(c.sandbox_tuning().unwrap().tmp_size, "2g");
        let err = format!(
            "{:#}",
            Config::parse("sandbox_tmp_size = \"lots\"").unwrap_err()
        );
        assert!(
            err.contains("sandbox_tmp_size") && err.contains("not a size"),
            "{err}"
        );
    }

    #[test]
    fn hidden_paths_are_the_builtin_ones_plus_the_configured_ones() {
        let home = Path::new("/home/u");
        let c = Config::parse(
            "sandbox_hide_paths = [\"~/extra/secrets\", \"/srv/x\"]\n\
             sandbox_expose_paths = [\"~/.config/gh/hosts.yml\", \"/run/user/1000/podman/podman.sock\"]",
        )
        .unwrap();
        let paths = with_home(home, || c.sandbox_hide_paths());
        for want in [
            "/home/u/.ssh",
            "/home/u/.config/gcloud",
            "/home/u/.netrc",
            "/home/u/extra/secrets",
            "/srv/x",
            "/run/docker.sock",
            "/var/run/docker.sock",
            "/run/podman",
            "/run/libvirt",
            "/run/systemd",
            "/run/dbus/system_bus_socket",
            "/run/gssproxy.sock",
            "/run/gssproxy.default.sock",
            "/run/.heim_org.h5l.kcm-socket",
        ] {
            assert!(
                paths.contains(&PathBuf::from(want)),
                "{want} missing from {paths:?}"
            );
        }
        // the credential files of the common tools are all there
        for tool in [
            ".config/gh",
            ".git-credentials",
            ".npmrc",
            ".cargo/credentials.toml",
            ".cargo/credentials",
            ".pypirc",
            ".config/rclone",
            ".local/share/keyrings",
            ".mozilla",
            ".config/google-chrome",
            ".config/chromium",
            ".cache/ibus",
            ".config/ibus/bus",
        ] {
            assert!(paths.contains(&home.join(tool)), "{tool}");
        }
        // nothing is resolved here: that happens for every command
        assert!(paths.contains(&PathBuf::from("/home/u/.gnupg")));
        let tuning = with_home(home, || c.sandbox_tuning().unwrap());
        // the configured ones, then what stays visible inside /run/systemd
        assert_eq!(
            tuning.expose_paths,
            [
                PathBuf::from("/home/u/.config/gh/hosts.yml"),
                PathBuf::from("/run/user/1000/podman/podman.sock"),
                PathBuf::from("/run/systemd/resolve"),
                PathBuf::from("/run/systemd/journal"),
                PathBuf::from("/run/systemd/system"),
            ]
        );
    }

    #[test]
    fn every_gssproxy_socket_is_found() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "gssproxy.sock",
            "gssproxy.default.sock",
            "gssproxy-nfs.sock",
            "gssproxy.pid",
            "other.sock",
        ] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let names: Vec<_> = gssproxy_sockets(dir.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "gssproxy-nfs.sock",
                "gssproxy.default.sock",
                "gssproxy.sock"
            ]
        );
        assert!(gssproxy_sockets(Path::new("/nonexistent-dir")).is_empty());
    }

    #[test]
    fn git_is_read_only_in_the_sandbox_unless_the_config_says_otherwise() {
        assert!(!Config::default().sandbox_tuning().unwrap().git_writable);
        let c = Config::parse("sandbox_git_writable = true").unwrap();
        assert!(c.sandbox_tuning().unwrap().git_writable);
        assert!(Config::parse("sandbox_git_writable = \"yes\"").is_err());
    }

    #[test]
    fn kept_variables_reach_the_sandbox_settings() {
        assert!(
            Config::default()
                .sandbox_tuning()
                .unwrap()
                .keep_env
                .is_empty()
        );
        let c = Config::parse("sandbox_keep_env = [\"GH_TOKEN\", \"AWS_PROFILE\"]").unwrap();
        assert_eq!(
            c.sandbox_tuning().unwrap().keep_env,
            ["GH_TOKEN", "AWS_PROFILE"]
        );
        assert!(Config::parse("sandbox_keep_env = \"GH_TOKEN\"").is_err());
    }

    #[test]
    fn the_runtime_directory_comes_from_the_environment_or_the_uid() {
        use std::ffi::OsString;
        assert_eq!(
            runtime_dir(Some(OsString::from("/run/user/7")), 1000),
            Path::new("/run/user/7")
        );
        for unusable in [None, Some(OsString::new()), Some(OsString::from("rel/dir"))] {
            assert_eq!(runtime_dir(unusable, 1000), Path::new("/run/user/1000"));
        }
        // the one of this process is among the hidden paths
        let want = runtime_dir(std::env::var_os("XDG_RUNTIME_DIR"), unsafe {
            libc::getuid()
        });
        assert!(Config::default().sandbox_hide_paths().contains(&want));
    }

    /// Run `f` with `$HOME` pointing at `home`.
    fn with_home<T>(home: &Path, f: impl FnOnce() -> T) -> T {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var_os("HOME");
        // SAFETY: serialized by LOCK; no other test in this module reads HOME concurrently.
        unsafe { std::env::set_var("HOME", home) };
        let out = f();
        // SAFETY: as above.
        unsafe {
            match old {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        out
    }

    #[test]
    fn home_is_expanded_only_as_a_leading_component() {
        let home = Path::new("/home/u");
        assert_eq!(
            expand_home(Path::new("~/x/y"), Some(home)),
            Path::new("/home/u/x/y")
        );
        assert_eq!(expand_home(Path::new("~"), Some(home)), home);
        assert_eq!(
            expand_home(Path::new("~other/x"), Some(home)),
            Path::new("~other/x")
        );
        assert_eq!(
            expand_home(Path::new("/abs"), Some(home)),
            Path::new("/abs")
        );
        assert_eq!(expand_home(Path::new("~/x"), None), Path::new("~/x"));
    }

    #[test]
    fn compaction_settings_have_defaults_and_are_checked() {
        let on = |t: Option<f64>, k| CompactionConfig {
            auto_threshold_pct: t,
            keep_turns: k,
        };
        // (config text, expected settings or a word the error must contain)
        let cases: [(&str, Result<CompactionConfig, &str>); 8] = [
            ("", Ok(on(Some(80.0), 2))),
            ("compact_threshold_pct = 65.5", Ok(on(Some(65.5), 2))),
            ("compact_threshold_pct = 100", Ok(on(Some(100.0), 2))),
            ("auto_compact = false", Ok(on(None, 2))),
            ("compact_keep_turns = 5", Ok(on(Some(80.0), 5))),
            ("compact_threshold_pct = 0", Err("compact_threshold_pct")),
            ("compact_threshold_pct = 120", Err("compact_threshold_pct")),
            ("compact_keep_turns = 0", Err("compact_keep_turns")),
        ];
        for (text, want) in cases {
            let got = Config::parse(text).unwrap().compaction();
            match want {
                Ok(w) => assert_eq!(got.unwrap(), w, "{text}"),
                Err(word) => assert!(got.unwrap_err().to_string().contains(word), "{text}"),
            }
        }
        assert!(Config::parse("compact_threshold_pct = \"x\"").is_err());
    }

    #[test]
    fn rejects_unknown_keys_and_bad_effort() {
        assert!(Config::parse("bogus = 1").is_err());
        assert!(
            Config {
                effort: Some("nope".into()),
                ..Default::default()
            }
            .effort()
            .is_err()
        );
    }

    fn resolve(c: &Config, name: Option<&str>) -> Result<ResolvedProvider> {
        resolve_provider(c, name, Effort::High)
    }

    #[test]
    fn resolves_providers() {
        let c = Config::parse(SAMPLE).unwrap();
        // Keyless local server from config; model comes from the provider entry.
        let r = resolve(&c, Some("ollama")).unwrap();
        assert_eq!(
            (r.name.as_str(), r.default_model.as_deref()),
            ("ollama", Some("qwen3-coder"))
        );
        // Config default provider needs its (unset) key, and the error says which.
        let err = format!("{:#}", resolve(&c, None).err().unwrap());
        assert!(err.contains("CODEFORME_TEST_GROQ_KEY_UNSET"), "{err}");
        let err = resolve(&c, Some("nope")).err().unwrap().to_string();
        assert!(
            err.contains("unknown provider") && err.contains("ollama"),
            "{err}"
        );
    }

    #[test]
    fn custom_provider_needs_base_url() {
        let c = Config::parse("[providers.x]\nkind = \"openai_compat\"").unwrap();
        assert!(
            resolve(&c, Some("x"))
                .err()
                .unwrap()
                .to_string()
                .contains("base_url")
        );
    }

    #[test]
    fn missing_explicit_config_is_an_error_but_default_is_not() {
        assert!(Config::load(Some(Path::new("/nonexistent/codeforme.toml"))).is_err());
    }

    #[test]
    fn language_servers_are_configured_per_name_and_checked_when_loaded() {
        let c = Config::parse(
            r#"
            lsp_timeout_secs = 45
            lsp_index_wait_secs = 5
            [lsp.rust-analyzer]
            command = "/opt/ra/bin/rust-analyzer"
            enabled = true
            [lsp.gopls]
            enabled = false
            [lsp.zls]
            command = "zls"
            extensions = ["zig"]
            root_markers = ["build.zig"]
            [lsp.zls.settings.zls]
            enable_snippets = false
            "#,
        )
        .unwrap();
        let l = c.lsp_config().unwrap();
        assert_eq!((l.timeout_secs, l.index_wait_secs), (Some(45), Some(5)));
        let specs = l.specs().unwrap();
        let find = |n: &str| specs.iter().find(|s| s.name == n).unwrap();
        assert_eq!(find("rust-analyzer").command, "/opt/ra/bin/rust-analyzer");
        assert!(!find("gopls").enabled);
        assert_eq!(find("zls").root_markers, ["build.zig"]);
        assert_eq!(
            find("zls").settings.as_ref().unwrap()["zls"]["enable_snippets"],
            false
        );
        assert_eq!(
            Config::default()
                .lsp_config()
                .unwrap()
                .specs()
                .unwrap()
                .len(),
            6
        );
        for (text, want) in [
            ("[lsp.zls]\ncommand = \"zls\"\n", "[lsp.zls]"),
            ("[lsp.rust-analyzer]\ncmd = \"x\"\n", "unknown field"),
            (
                "lsp_timeout_secs = 0\n",
                "lsp_timeout_secs must be at least 1",
            ),
        ] {
            let err = format!("{:#}", Config::parse(text).unwrap_err());
            assert!(err.contains(want), "{text}: {err}");
        }
    }
}
