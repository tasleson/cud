//! The credentials kept out of the environment of processes that run the project's own code
//! (`lint`, the language servers), on top of the sandbox.

use crate::sandbox::SandboxConfig;
use std::ffi::OsString;

/// Credentials kept from the processes that run the project's own code (linters, language
/// servers). Build scripts and plugins have no business with the keys codeforme itself or a
/// CI job holds. Names that vary (a provider's `api_key_env`) come from the configuration, see
/// `SandboxConfig::scrub_env`. `bash` keeps the whole environment: its commands are chosen
/// by the model, shown to the user and asked about, and a person may well want `gh` or
/// `aws` to work there.
const SECRET_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_SECRET",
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
    "DOCKER_PASSWORD",
    "SSH_AUTH_SOCK",
];
/// Every variable with one of these prefixes is removed too.
const SECRET_ENV_PREFIXES: &[&str] = &["CODEFORME_"];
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
}
