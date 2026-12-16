//! Small text helpers shared by the crates that print for people.

/// `""` for one, `"s"` otherwise: `format!("{n} file{}", plural(n))`.
pub fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// `s` cut to at most `max` characters (never in the middle of one), with `...` appended
/// when something was cut.
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plural_and_clip() {
        assert_eq!((0..3).map(plural).collect::<Vec<_>>(), ["s", "", "s"]);
        for (s, max, want) in [
            ("abc", 5, "abc"),
            ("abc", 3, "abc"),
            ("abcd", 3, "abc..."),
            ("h\u{e9}llo", 2, "h\u{e9}..."),
            ("", 0, ""),
        ] {
            assert_eq!(clip(s, max), want, "{s:?} {max}");
        }
    }
}
