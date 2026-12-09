//! Fencing text that came from outside (files, command output, web pages) so that it reads
//! as data and cannot pretend to end the fence.

/// Opens and closes the block that holds such text.
pub const UNTRUSTED_OPEN: &str = "<untrusted>";
pub const UNTRUSTED_CLOSE: &str = "</untrusted>";

/// `text` with every `</` that is followed by optional whitespace and then `untrusted`, in
/// any case, turned into `<\/`, so nothing in it can close (or look like it closes) the block.
pub fn neutralise_close(text: &str) -> String {
    const NAME: &str = "untrusted";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("</") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let name = after.trim_start();
        let closes = name
            .get(..NAME.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(NAME));
        out.push_str(if closes { "<\\/" } else { "</" });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `text` inside an `<untrusted>` block it cannot close.
pub fn fence_untrusted(text: &str) -> String {
    format!(
        "{UNTRUSTED_OPEN}\n{}\n{UNTRUSTED_CLOSE}",
        neutralise_close(text)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_of_the_closing_tag_is_neutralised() {
        for (input, want) in [
            ("a </untrusted> b", "a <\\/untrusted> b"),
            ("</UNTRUSTED>", "<\\/UNTRUSTED>"),
            ("</UnTrUsTeD >", "<\\/UnTrUsTeD >"),
            ("</ untrusted>", "<\\/ untrusted>"),
            ("</\n\tuntrusted\n>", "<\\/\n\tuntrusted\n>"),
            ("</untrusted></untrusted>", "<\\/untrusted><\\/untrusted>"),
            ("</</untrusted>", "</<\\/untrusted>"),
            // not closing tags
            ("</div> </untrust> </", "</div> </untrust> </"),
            ("<untrusted>", "<untrusted>"),
            ("é</untrusted>é", "é<\\/untrusted>é"),
        ] {
            assert_eq!(neutralise_close(input), want, "{input:?}");
        }
    }

    #[test]
    fn the_fence_holds_one_closing_tag() {
        let fenced = fence_untrusted("x </untrusted> y");
        assert_eq!(fenced, "<untrusted>\nx <\\/untrusted> y\n</untrusted>");
        assert_eq!(fenced.matches(UNTRUSTED_CLOSE).count(), 1);
    }
}
