//! Rendering: turning models into terminal output.

pub mod backend;
pub mod draw;
pub mod glyphs;

/// Text from someone else (an engine, a plugin manifest, a git remote) made
/// safe to show: terminal control sequences are removed, as are the
/// invisible and bidirectional formatting characters that could make what is
/// shown read differently from what it is. Line breaks are kept.
pub fn untrusted(text: &str) -> String {
    coda_render::text::strip_invisible(&coda_render::text::sanitize(text))
}

/// [`untrusted`], on one line: for a value placed inside a sentence or a
/// notice, where a line break would forge a line of its own.
pub fn untrusted_line(text: &str) -> String {
    untrusted(text)
        .split('\n')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_text_loses_escapes_and_bidi_overrides() {
        let hostile = "a\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\ \u{202E}cba\u{2066}";
        let safe = untrusted(hostile);
        assert!(!safe.contains('\u{1b}'), "{safe:?}");
        assert!(!safe.contains('\u{202E}'), "{safe:?}");
        assert!(!safe.contains('\u{2066}'), "{safe:?}");
        assert_eq!(safe, "alink cba");
        assert_eq!(untrusted("one\ntwo"), "one\ntwo");
        assert_eq!(untrusted_line("one\n  two\r\n\nthree"), "one two three");
    }
}
