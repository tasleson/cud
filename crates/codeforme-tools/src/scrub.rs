//! The credentials kept out of the environment of processes that run the project's own code
//! (`lint`, the language servers) and of the shell while a sandbox is active.

use crate::sandbox::SandboxConfig;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Credentials kept from the processes that run the project's own code (linters, language
/// servers) and from the shell while a sandbox is active. Build scripts, plugins and the
/// commands the model writes have no business with the keys codeforme itself or a CI job
/// holds, and with a sandbox they could only send them to the network. Names that vary (a
/// provider's `api_key_env`) come from the configuration, see `SandboxConfig::scrub_env`.
/// Without a sandbox (`sandbox = "off"`, or no backend that works) the shell keeps its whole
/// environment, and `SandboxTuning::keep_env` names variables the sandboxed shell keeps.
///
/// The socket variables are here because they lead to services that act with the user's
/// rights: the ssh and gpg agents and the session bus.
const SECRET_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "HF_TOKEN",
    "HUGGING_FACE_HUB_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
    "AZURE_CLIENT_SECRET",
    "AZURE_CLIENT_CERTIFICATE_PASSWORD",
    "AZURE_PASSWORD",
    "AZURE_STORAGE_KEY",
    "AZURE_STORAGE_CONNECTION_STRING",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "CI_JOB_TOKEN",
    "BITBUCKET_TOKEN",
    "NPM_TOKEN",
    "NODE_AUTH_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_TOKEN",
    "TWINE_PASSWORD",
    "UV_PUBLISH_TOKEN",
    "UV_PUBLISH_PASSWORD",
    "DOCKER_PASSWORD",
    "VAULT_TOKEN",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "DBUS_SESSION_BUS_ADDRESS",
];
/// The user's runtime directory, which holds the sockets of the session. Removed from the
/// environment only where the sandbox hides it (see [`runtime_dir_hidden`]).
const RUNTIME_DIR_VAR: &str = "XDG_RUNTIME_DIR";
/// Every variable with one of these prefixes is removed too.
const SECRET_ENV_PREFIXES: &[&str] = &["CODEFORME_", "POETRY_PYPI_TOKEN_"];
/// `CARGO_REGISTRIES_<NAME>_TOKEN`
const CARGO_REGISTRIES_PREFIX: &str = "CARGO_REGISTRIES_";
const TOKEN_SUFFIX: &str = "_TOKEN";

pub(crate) fn is_secret_name(name: &str, configured: &[String]) -> bool {
    SECRET_ENV.contains(&name)
        || configured.iter().any(|c| c == name)
        || SECRET_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
        || (name.starts_with(CARGO_REGISTRIES_PREFIX) && name.ends_with(TOKEN_SUFFIX))
}

/// The variables of `environment` that a child running project code must not inherit.
pub(crate) fn secret_vars(
    environment: impl Iterator<Item = OsString>,
    configured: &[String],
) -> Vec<OsString> {
    environment
        .filter(|k| k.to_str().is_some_and(|k| is_secret_name(k, configured)))
        .collect()
}

/// The variables of this process's environment that a child running project code must not
/// inherit.
pub(crate) fn scrubbed_vars(sandbox: &SandboxConfig) -> Vec<OsString> {
    secret_vars(std::env::vars_os().map(|(k, _)| k), &sandbox.scrub_env)
}

/// The same for the shell of a sandbox, less the variables the user chose to keep
/// (`sandbox_keep_env`).
pub(crate) fn scrubbed_vars_for_shell(sandbox: &SandboxConfig) -> Vec<OsString> {
    let mut vars = scrubbed_vars(sandbox);
    vars.retain(|k| !is_kept(k, &sandbox.tuning.keep_env));
    vars
}

fn is_kept(name: &OsStr, keep: &[String]) -> bool {
    name.to_str().is_some_and(|n| keep.iter().any(|k| k == n))
}

/// `XDG_RUNTIME_DIR` as a variable to remove, if it names a directory the sandbox hides (it
/// points at nothing usable from there) and the user did not ask to keep it.
pub(crate) fn runtime_dir_hidden(sandbox: &SandboxConfig, hidden: &[PathBuf]) -> Option<OsString> {
    let value = std::env::var_os(RUNTIME_DIR_VAR)?;
    if is_kept(OsStr::new(RUNTIME_DIR_VAR), &sandbox.tuning.keep_env) {
        return None;
    }
    let real = Path::new(&value).canonicalize().ok()?;
    hidden
        .iter()
        .any(|h| real.starts_with(h))
        .then(|| OsString::from(RUNTIME_DIR_VAR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_recognized_by_name() {
        let configured = vec!["MY_PROVIDER_KEY".to_string()];
        for (name, want) in [
            ("ANTHROPIC_API_KEY", true),
            ("OPENAI_API_KEY", true),
            ("AWS_SECRET_ACCESS_KEY", true),
            ("GITHUB_TOKEN", true),
            ("GH_TOKEN", true),
            ("HF_TOKEN", true),
            ("SSH_AUTH_SOCK", true),
            ("SSH_AGENT_PID", true),
            ("GPG_AGENT_INFO", true),
            ("DBUS_SESSION_BUS_ADDRESS", true),
            ("AZURE_CLIENT_SECRET", true),
            ("POETRY_PYPI_TOKEN_PYPI", true),
            ("GOOGLE_APPLICATION_CREDENTIALS", true),
            ("MY_PROVIDER_KEY", true),
            ("CODEFORME_TEST_GROQ_KEY", true),
            ("CODEFORME_ANYTHING", true),
            ("CARGO_REGISTRIES_PRIVATE_TOKEN", true),
            ("CARGO_REGISTRIES_PRIVATE_INDEX", false),
            ("PATH", false),
            ("HOME", false),
            ("CARGO_HOME", false),
            ("RUSTUP_HOME", false),
        ] {
            assert_eq!(is_secret_name(name, &configured), want, "{name}");
        }
        let vars = ["PATH", "GH_TOKEN", "MY_PROVIDER_KEY", "HOME"].map(OsString::from);
        assert_eq!(
            secret_vars(vars.into_iter(), &configured),
            ["GH_TOKEN", "MY_PROVIDER_KEY"].map(OsString::from)
        );
    }

    #[test]
    fn the_shell_keeps_what_the_user_asked_to_keep() {
        // set in this process under names nothing else uses
        const SECRET: &str = "CFM_SCRUB_TEST_PROVIDER_KEY";
        const KEPT: &str = "CFM_SCRUB_TEST_KEPT_KEY";
        // SAFETY: names unique to this test; no other test reads or writes them.
        unsafe {
            std::env::set_var(SECRET, "x");
            std::env::set_var(KEPT, "y");
        }
        let mut sandbox = SandboxConfig {
            scrub_env: vec![SECRET.into(), KEPT.into()],
            ..SandboxConfig::default()
        };
        let has = |vars: &[OsString], n: &str| vars.iter().any(|v| v == n);
        let all = scrubbed_vars_for_shell(&sandbox);
        assert!(has(&all, SECRET) && has(&all, KEPT));
        sandbox.tuning.keep_env = vec![KEPT.into()];
        let shell = scrubbed_vars_for_shell(&sandbox);
        assert!(has(&shell, SECRET) && !has(&shell, KEPT));
        // linters and language servers have no use for what the shell keeps
        assert!(has(&scrubbed_vars(&sandbox), KEPT));
    }

    #[test]
    fn the_runtime_dir_variable_goes_only_where_the_directory_is_hidden() {
        let Some(dir) = std::env::var_os(RUNTIME_DIR_VAR).map(PathBuf::from) else {
            eprintln!("SKIP: XDG_RUNTIME_DIR is not set here");
            return;
        };
        let Ok(real) = dir.canonicalize() else {
            eprintln!("SKIP: XDG_RUNTIME_DIR does not exist");
            return;
        };
        let mut sandbox = SandboxConfig::default();
        let removed = runtime_dir_hidden(&sandbox, std::slice::from_ref(&real));
        assert_eq!(removed, Some(OsString::from(RUNTIME_DIR_VAR)));
        assert_eq!(
            runtime_dir_hidden(&sandbox, &[PathBuf::from("/nowhere")]),
            None
        );
        sandbox.tuning.keep_env = vec![RUNTIME_DIR_VAR.into()];
        assert_eq!(runtime_dir_hidden(&sandbox, &[real]), None);
    }
}
