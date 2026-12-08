//! Output caps shared by the tools that can produce large results.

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

#[cfg(test)]
mod tests {
    use super::*;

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
