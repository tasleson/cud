//! Auto mode as the command line sets it up: whether it is on, which model judges, and the
//! permission settings it leaves standing.

use crate::config::{Config, resolve_provider};
use crate::setup::Choice;
use anyhow::{Result, bail};
use codeforme_perm::auto::{
    ApprovalMode, ClassifierConfig, Limits, ModelClassifier, ModelSettings, PolicySlots,
    detect_environment, sanitize, sanitize_note,
};
use codeforme_perm::{AutoMode, Mode, PermissionsConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Auto mode is on for `--auto` or `permissions.mode = "auto"`.
pub fn wanted(config: &Config, flag: bool) -> bool {
    flag || config.permissions.mode == ApprovalMode::Auto
}

/// `--yes` approves every call and auto mode has a classifier judge them, so only one of the
/// two can be in force.
pub fn check_mode(auto: bool, mode: Mode) -> Result<()> {
    if auto && mode == Mode::AutoYes {
        bail!(
            "--yes cannot be combined with auto mode (`--auto` or `permissions.mode = \"auto\"`): \
             --yes approves every call, auto mode has a classifier judge them. Use one of the two"
        );
    }
    Ok(())
}

/// Everything a session in auto mode needs beyond an ordinary one.
pub struct AutoSetup {
    pub mode: AutoMode,
    /// The permission settings without the rules that grant arbitrary code execution.
    pub permissions: PermissionsConfig,
    /// What to tell the user at the start (rules that were ignored).
    pub notes: Vec<String>,
}

pub fn settings(config: &ClassifierConfig) -> ModelSettings {
    let defaults = ModelSettings::default();
    ModelSettings {
        stage1_max_tokens: config
            .stage1_max_tokens
            .unwrap_or(defaults.stage1_max_tokens),
        stage2_max_tokens: config
            .stage2_max_tokens
            .unwrap_or(defaults.stage2_max_tokens),
        timeout: config
            .timeout_secs
            .map_or(defaults.timeout, Duration::from_secs),
        limits: Limits {
            transcript: config
                .transcript_chars
                .unwrap_or(defaults.limits.transcript),
            ..defaults.limits
        },
    }
}

/// Which provider and model judge: the ones the configuration names, else the session's.
fn classifier_model(
    config: &Config,
    choice: &Choice,
) -> Result<(Arc<dyn codeforme_core::Provider>, String)> {
    let named = &config.permissions.classifier;
    let Some(provider_name) = named.provider.as_deref() else {
        let model = named.model.clone().unwrap_or_else(|| choice.model.clone());
        return Ok((choice.provider.clone(), model));
    };
    let resolved = resolve_provider(config, Some(provider_name), choice.effort)?;
    let Some(model) = named.model.clone().or(resolved.default_model) else {
        bail!(
            "the classifier provider `{provider_name}` needs a model: set `model` under \
             [permissions.classifier], or `default_model` in [providers.{provider_name}]"
        );
    };
    Ok((resolved.provider, model))
}

pub fn setup(config: &Config, choice: &Choice, workspace: &Path) -> Result<AutoSetup> {
    let (provider, model) = classifier_model(config, choice)?;
    let slots = PolicySlots::merged(&detect_environment(workspace), &config.permissions.policy);
    let classifier = ModelClassifier::new(provider, model, slots)
        .with_settings(settings(&config.permissions.classifier));
    let (permissions, ignored) = sanitize(&config.permissions);
    Ok(AutoSetup {
        mode: AutoMode::new(Arc::new(classifier)),
        permissions,
        notes: sanitize_note(&ignored).into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_providers::MockProvider;
    use codeforme_providers::anthropic::Effort;

    fn choice() -> Choice {
        Choice {
            provider_name: "mock".into(),
            provider: Arc::new(MockProvider::new(vec![])),
            model: "session-model".into(),
            effort: Effort::High,
            uses_effort: false,
        }
    }

    fn config(toml: &str) -> Config {
        Config::parse(toml).unwrap()
    }

    #[test]
    fn auto_mode_is_on_for_the_flag_or_the_config() {
        for (toml, flag, want) in [
            ("", false, false),
            ("", true, true),
            ("[permissions]\nmode = \"auto\"", false, true),
            ("[permissions]\nmode = \"default\"", false, false),
        ] {
            assert_eq!(wanted(&config(toml), flag), want, "{toml:?} {flag}");
        }
        assert!(Config::parse("[permissions]\nmode = \"sometimes\"").is_err());
    }

    #[test]
    fn yes_and_auto_exclude_each_other() {
        for (auto, mode, ok) in [
            (false, Mode::AutoYes, true),
            (true, Mode::Normal, true),
            (true, Mode::ReadOnly, true),
            (true, Mode::AutoYes, false),
        ] {
            let r = check_mode(auto, mode);
            assert_eq!(r.is_ok(), ok, "{auto} {mode:?}");
            if let Err(e) = r {
                assert!(e.to_string().contains("--yes cannot be combined"), "{e}");
            }
        }
    }

    #[test]
    fn the_classifier_defaults_to_the_sessions_model_and_can_be_pointed_elsewhere() {
        let c = choice();
        let (p, model) = classifier_model(&config(""), &c).unwrap();
        assert_eq!((p.name(), model.as_str()), ("mock", "session-model"));
        // only a model: the session's provider
        let (p, model) =
            classifier_model(&config("[permissions.classifier]\nmodel = \"small\""), &c).unwrap();
        assert_eq!((p.name(), model.as_str()), ("mock", "small"));
        // a provider from the configuration, with its own default model or one given here
        let providers =
            "[providers.local]\nbase_url = \"http://127.0.0.1:9/v1\"\ndefault_model = \"qwen\"\n";
        let (p, model) = classifier_model(
            &config(&format!(
                "{providers}[permissions.classifier]\nprovider = \"local\""
            )),
            &c,
        )
        .unwrap();
        assert_eq!((p.name(), model.as_str()), ("local", "qwen"));
        let (_, model) = classifier_model(
            &config(&format!(
                "{providers}[permissions.classifier]\nprovider = \"local\"\nmodel = \"other\""
            )),
            &c,
        )
        .unwrap();
        assert_eq!(model, "other");
    }

    #[test]
    fn a_misnamed_classifier_provider_or_a_missing_model_is_explained() {
        let c = choice();
        let unknown =
            classifier_model(&config("[permissions.classifier]\nprovider = \"nope\""), &c)
                .err()
                .unwrap()
                .to_string();
        assert!(unknown.contains("unknown provider `nope`"), "{unknown}");
        let no_model = classifier_model(
            &config(
                "[providers.local]\nbase_url = \"http://127.0.0.1:9/v1\"\n[permissions.classifier]\nprovider = \"local\"",
            ),
            &c,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(no_model.contains("needs a model"), "{no_model}");
    }

    #[test]
    fn classifier_settings_override_the_defaults_one_by_one() {
        let d = settings(&ClassifierConfig::default());
        assert_eq!(d, ModelSettings::default());
        let s = settings(
            &config("[permissions.classifier]\nstage1_max_tokens = 128\ntimeout_secs = 5\ntranscript_chars = 4000")
                .permissions
                .classifier,
        );
        assert_eq!(
            (s.stage1_max_tokens, s.stage2_max_tokens),
            (128, d.stage2_max_tokens)
        );
        assert_eq!(s.timeout, Duration::from_secs(5));
        assert_eq!(s.limits.transcript, 4000);
        assert_eq!(s.limits.script, d.limits.script);
    }

    #[test]
    fn setup_drops_code_execution_rules_and_says_which() {
        let cfg = config(
            "[permissions]\nmode = \"auto\"\n[[permissions.rules]]\ntool = \"bash\"\npattern = \"npm run *\"\naction = \"allow\"\n\
             [[permissions.rules]]\ntool = \"bash\"\npattern = \"cargo build *\"\naction = \"allow\"",
        );
        let setup = setup(&cfg, &choice(), Path::new(".")).unwrap();
        assert_eq!(setup.permissions.rules.len(), 1);
        assert_eq!(setup.notes.len(), 1);
        assert!(setup.notes[0].contains("npm run *"), "{:?}", setup.notes);
    }
}
