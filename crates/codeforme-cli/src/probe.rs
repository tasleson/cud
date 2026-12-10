//! The injection probe as the command line sets it up: whether it is on, and which model, if
//! any, checks what the heuristics flag.

use crate::auto::{classifier_model, resolve_model};
use crate::config::Config;
use crate::setup::Choice;
use anyhow::Result;
use codeforme_core::OutputScreen;
use codeforme_perm::probe::llm::{DEFAULT_MAX_TOKENS, DEFAULT_TIMEOUT, ModelProbe};
use codeforme_perm::probe::{InjectionScreen, ProbeConfig};
use std::sync::Arc;
use std::time::Duration;

const SECTION: &str = "permissions.injection_probe";

/// The model that checks flagged output: the probe's own provider and model if the
/// configuration names either, else the classifier's, else the session's.
fn probe_model(
    config: &Config,
    choice: &Choice,
    probe: &ProbeConfig,
) -> Result<(Arc<dyn codeforme_core::Provider>, String)> {
    if probe.provider.is_some() || probe.model.is_some() {
        resolve_model(
            config,
            choice,
            probe.provider.as_deref(),
            probe.model.as_deref(),
            SECTION,
        )
    } else {
        classifier_model(config, choice)
    }
}

/// The screen for a session, or `None` when `permissions.injection_probe.enabled` is off.
pub fn setup(config: &Config, choice: &Choice) -> Result<Option<Arc<dyn OutputScreen>>> {
    let probe = &config.permissions.injection_probe;
    if !probe.enabled {
        return Ok(None);
    }
    let mut screen = InjectionScreen::new(probe);
    if probe.llm {
        let (provider, model) = probe_model(config, choice, probe)?;
        let model_probe = ModelProbe::new(provider, model)
            .with_max_tokens(probe.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS))
            .with_timeout(
                probe
                    .timeout_secs
                    .map_or(DEFAULT_TIMEOUT, Duration::from_secs),
            );
        screen = screen.with_llm(Arc::new(model_probe), probe.llm_scope);
    }
    Ok(Some(Arc::new(screen)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::OutputTrust;
    use codeforme_perm::probe::LlmScope;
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
    fn the_heuristics_are_on_by_default_and_the_model_check_is_off() {
        let c = Config::default();
        assert!(c.permissions.injection_probe.enabled);
        assert!(!c.permissions.injection_probe.llm);
        assert_eq!(c.permissions.injection_probe.llm_scope, LlmScope::Flagged);
        let screen = setup(&c, &choice()).unwrap().expect("on by default");
        assert!(screen.applies("read_file", OutputTrust::Untrusted));
        assert!(!screen.applies("edit", OutputTrust::Trusted));
    }

    #[test]
    fn it_can_be_turned_off_tuned_and_given_a_model() {
        let c = config("[permissions.injection_probe]\nenabled = false");
        assert!(setup(&c, &choice()).unwrap().is_none());
        let c = config(
            r#"
            [permissions.injection_probe]
            llm = true
            llm_scope = "web"
            threshold = 7
            max_tokens = 64
            timeout_secs = 5
            tools = { include = ["edit"], exclude = ["list_dir"] }
            "#,
        );
        let p = &c.permissions.injection_probe;
        assert_eq!(
            (p.llm, p.llm_scope, p.threshold),
            (true, LlmScope::Web, Some(7))
        );
        let screen = setup(&c, &choice()).unwrap().unwrap();
        assert!(screen.applies("edit", OutputTrust::Trusted));
        assert!(!screen.applies("list_dir", OutputTrust::Untrusted));
    }

    #[test]
    fn a_misspelt_setting_or_scope_is_refused() {
        for bad in [
            "[permissions.injection_probe]\nllm_scope = \"all\"",
            "[permissions.injection_probe]\nenable = true",
            "[permissions.injection_probe.tools]\nskip = [\"x\"]",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_model_is_the_probes_own_else_the_classifiers_else_the_sessions() {
        let c = choice();
        let providers =
            "[providers.local]\nbase_url = \"http://127.0.0.1:9/v1\"\ndefault_model = \"qwen\"\n";
        for (toml, want) in [
            (
                "[permissions.injection_probe]\nllm = true",
                ("mock", "session-model"),
            ),
            (
                "[permissions.classifier]\nmodel = \"judge\"\n[permissions.injection_probe]\nllm = true",
                ("mock", "judge"),
            ),
            (
                "[permissions.classifier]\nmodel = \"judge\"\n[permissions.injection_probe]\nllm = true\nmodel = \"tiny\"",
                ("mock", "tiny"),
            ),
        ] {
            let cfg = config(toml);
            let (p, model) = probe_model(&cfg, &c, &cfg.permissions.injection_probe).unwrap();
            assert_eq!((p.name(), model.as_str()), want, "{toml}");
        }
        let cfg = config(&format!(
            "{providers}[permissions.injection_probe]\nllm = true\nprovider = \"local\""
        ));
        let (p, model) = probe_model(&cfg, &c, &cfg.permissions.injection_probe).unwrap();
        assert_eq!((p.name(), model.as_str()), ("local", "qwen"));
        // a provider that is not configured is explained
        let cfg = config("[permissions.injection_probe]\nllm = true\nprovider = \"nope\"");
        let e = setup(&cfg, &c).err().unwrap().to_string();
        assert!(e.contains("unknown provider `nope`"), "{e}");
    }
}
