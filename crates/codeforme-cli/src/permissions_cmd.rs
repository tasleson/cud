//! `codeforme permissions`: what auto mode is told, before and after the config file.

use crate::PermissionsCommand;
use crate::auto::settings;
use crate::config::Config;
use anyhow::{Context, Result};
use codeforme_perm::auto::{
    ApprovalMode, MAX_CONSECUTIVE, MAX_TOTAL, PolicySlots, detect_environment, sanitize,
    sanitize_note,
};
use codeforme_perm::probe::detect::DEFAULT_THRESHOLD;
use codeforme_perm::probe::{LlmScope, ProbeConfig};
use std::fmt::Write as _;
use std::path::Path;

const CONFIG_HINT: &str = "\
Change a slot in the config file with `extend` (add to the built-in entries) or `replace`
(use these instead), for example:

  [permissions.policy.block_rules]
  extend = [\"Never run terraform apply.\"]

  [permissions.policy.environment]
  extend = [\"Trusted: https://git.example.com/our-org/\"]";

pub fn permissions(config: &Config, command: &PermissionsCommand) -> Result<()> {
    let cwd = std::env::current_dir().context("cannot determine the current directory")?;
    let text = match command {
        PermissionsCommand::Defaults => defaults_text(&cwd),
        PermissionsCommand::Show => effective_text(config, &cwd),
    };
    println!("{text}");
    Ok(())
}

/// The built-in slots for the repository in `dir`.
pub fn defaults_text(dir: &Path) -> String {
    let slots = PolicySlots::baseline(&detect_environment(dir));
    format!(
        "Built-in policy of auto mode (what the classifier is told; the environment entries \
         describe the repository in the current directory):\n\n{}\n\n{CONFIG_HINT}",
        slots.render()
    )
}

/// The policy in force for a session started in `dir`.
pub fn effective_text(config: &Config, dir: &Path) -> String {
    let perms = &config.permissions;
    let mut out = String::new();
    let on = perms.mode == ApprovalMode::Auto;
    let _ = writeln!(
        out,
        "mode: {} (`permissions.mode`; `--auto` turns auto mode on for one run)",
        if on {
            "auto"
        } else {
            "default: questions go to you"
        }
    );
    let c = &perms.classifier;
    let s = settings(c);
    let _ = writeln!(
        out,
        "classifier: provider {}, model {}; stage 1 up to {} tokens, stage 2 up to {} tokens, {} s per request",
        c.provider.as_deref().unwrap_or("the session's"),
        c.model.as_deref().unwrap_or("the session's"),
        s.stage1_max_tokens,
        s.stage2_max_tokens,
        s.timeout.as_secs()
    );
    let _ = writeln!(out, "{}", probe_text(&perms.injection_probe));
    let _ = writeln!(
        out,
        "limits: {MAX_CONSECUTIVE} blocked calls in a row or {MAX_TOTAL} in a session bring you back in (a headless run ends)"
    );
    let (_, ignored) = sanitize(perms);
    let _ = writeln!(
        out,
        "{}\n",
        sanitize_note(&ignored)
            .unwrap_or_else(|| "no permission rule is ignored in auto mode".to_string())
    );
    out.push_str(&PolicySlots::merged(&detect_environment(dir), &perms.policy).render());
    out
}

/// One line about the injection probe: what screens tool output, and with what.
fn probe_text(p: &ProbeConfig) -> String {
    if !p.enabled {
        return "injection probe: off (`permissions.injection_probe.enabled`)".into();
    }
    let model = if !p.llm {
        "no model check (`llm = true` adds one)".to_string()
    } else {
        let scope = match p.llm_scope {
            LlmScope::Flagged => "flagged output",
            LlmScope::Web => "flagged output and web content",
        };
        let name = |own: &Option<String>| match own {
            Some(n) => n.clone(),
            None => "that of the classifier, else the session's".to_string(),
        };
        format!(
            "model check of {scope} (provider: {}; model: {})",
            name(&p.provider),
            name(&p.model)
        )
    };
    format!(
        "injection probe: on, a score of {} flags tool output; {model}",
        p.threshold.unwrap_or(DEFAULT_THRESHOLD)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_list_the_three_slots_and_say_how_to_change_them() {
        let dir = tempfile::tempdir().unwrap();
        let text = defaults_text(dir.path());
        for needle in [
            "## Environment (the trust boundary)",
            "## Block rules",
            "## Allow exceptions",
            "Rewriting or deleting history",
            "[permissions.policy.block_rules]",
        ] {
            assert!(text.contains(needle), "{needle}\n{text}");
        }
    }

    #[test]
    fn the_effective_policy_shows_config_changes_and_ignored_rules() {
        let config = Config::parse(
            r#"
            [permissions]
            mode = "auto"
            [permissions.classifier]
            provider = "local"
            model = "judge"
            stage1_max_tokens = 64
            [permissions.injection_probe]
            llm = true
            llm_scope = "web"
            model = "tiny"
            threshold = 6
            [permissions.policy.block_rules]
            extend = ["Never run terraform apply."]
            [permissions.policy.allow_exceptions]
            replace = ["Only this."]
            [[permissions.rules]]
            tool = "bash"
            pattern = "python *"
            action = "allow"
            "#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let text = effective_text(&config, dir.path());
        for needle in [
            "mode: auto",
            "a score of 6 flags tool output; model check of flagged output and web content (provider: that of the classifier, else the session's; model: tiny)",
            "provider local, model judge; stage 1 up to 64 tokens",
            "rule 1: allow bash `python *`",
            "Never run terraform apply.",
            "1. Only this.",
            "Rewriting or deleting history",
        ] {
            assert!(text.contains(needle), "{needle}\n{text}");
        }
        let plain = effective_text(&Config::default(), dir.path());
        assert!(
            plain.contains("injection probe: on, a score of 5 flags tool output; no model check"),
            "{plain}"
        );
        assert!(plain.contains("default: questions go to you"), "{plain}");
        assert!(plain.contains("the session's"), "{plain}");
        assert!(plain.contains("no permission rule is ignored"), "{plain}");
    }
}
