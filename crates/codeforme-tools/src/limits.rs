//! Output caps shared by the tools that can produce large results, and the one way they say
//! how long ago something was.

use codeforme_core::plural;
use std::time::Duration;

/// Maximum bytes a read-only tool returns before truncating.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Truncate `text` to [`MAX_OUTPUT_BYTES`] at a line boundary and say so, with `hint`
/// telling the model how to narrow the request.
pub fn cap_output(mut text: String, hint: &str) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text;
    }
    let mut cut = MAX_OUTPUT_BYTES;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    if let Some(nl) = text[..cut].rfind('\n') {
        cut = nl + 1;
    }
    text.truncate(cut);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "[truncated at {MAX_OUTPUT_BYTES} bytes; {hint}]\n"
    ));
    text
}

const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 3600;
const SECS_PER_DAY: u64 = 86_400;
/// Ages below this many days read in days, then in months, then in years.
const DAYS_BEFORE_MONTHS: u64 = 60;
const DAYS_BEFORE_YEARS: u64 = 730;

/// `3 hours`, `2 days`, `5 months`: coarse, for how old something is.
pub(crate) fn format_age(age: Duration) -> String {
    let secs = age.as_secs();
    let days = secs / SECS_PER_DAY;
    let (n, unit) = match secs {
        s if s < SECS_PER_MINUTE => return "under a minute".into(),
        s if s < SECS_PER_HOUR => (s / SECS_PER_MINUTE, "minute"),
        s if s < SECS_PER_DAY => (s / SECS_PER_HOUR, "hour"),
        _ if days < DAYS_BEFORE_MONTHS => (days, "day"),
        _ if days < DAYS_BEFORE_YEARS => (days / 30, "month"),
        _ => (days / 365, "year"),
    };
    format!(
        "{n} {unit}{}",
        plural(usize::try_from(n).unwrap_or(usize::MAX))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_naturally() {
        for (secs, want) in [
            (5, "under a minute"),
            (60, "1 minute"),
            (150, "2 minutes"),
            (3600, "1 hour"),
            (7200 + 60, "2 hours"),
            (86_400, "1 day"),
            (3 * 86_400 + 5, "3 days"),
            (59 * 86_400, "59 days"),
            (60 * 86_400, "2 months"),
            (729 * 86_400, "24 months"),
            (730 * 86_400, "2 years"),
        ] {
            assert_eq!(format_age(Duration::from_secs(secs)), want, "{secs}");
        }
    }

    #[test]
    fn caps_at_line_boundary_with_note() {
        let small = "abc\n".to_string();
        assert_eq!(cap_output(small.clone(), "x"), small);
        let big = "line\n".repeat(MAX_OUTPUT_BYTES);
        let out = cap_output(big, "narrow it");
        assert!(out.len() < MAX_OUTPUT_BYTES + 100);
        assert!(out.ends_with("narrow it]\n"));
        assert!(out.contains("line\n[truncated"));
        // multibyte text does not panic
        let _ = cap_output("é".repeat(MAX_OUTPUT_BYTES), "h");
    }
}
