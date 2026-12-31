//! The name of a session. The person gives it: no model, no project and no text from outside sets one.

/// The most characters of a name.
pub const MAX_CHARS: usize = 60;

const LENGTH: &str = "A session name has 1 to 60 characters.";
const HIDDEN: &str = "A session name cannot have line breaks or hidden characters.";

/// `text` as a name: trimmed, with one space between its words. The error is one line for the
/// person. Each name is checked here, also one from a file.
pub fn session_name(text: &str) -> Result<String, &'static str> {
    // Before the spaces are joined: some of these count as spaces.
    if text.chars().any(is_hidden) {
        return Err(HIDDEN);
    }
    let name = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if (1..=MAX_CHARS).contains(&name.chars().count()) { Ok(name) } else { Err(LENGTH) }
}

/// Control characters and line breaks, and what changes the direction or shows nothing by itself.
fn is_hidden(letter: char) -> bool {
    letter.is_control()
        || matches!(
            letter,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{2800}' | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}' | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_trimmed_and_its_spaces_are_joined() {
        assert_eq!(session_name("  Release \u{a0}  notes "), Ok("Release notes".to_owned()));
        assert_eq!(session_name("Заметки 🚀 日本語"), Ok("Заметки 🚀 日本語".to_owned()));
    }

    #[test]
    fn a_name_has_1_to_60_characters() {
        let longest = "ж".repeat(MAX_CHARS);
        assert_eq!(session_name(&format!(" {longest} ")), Ok(longest.clone()));
        for bad in ["", "   ", &format!("{longest}x")] {
            assert_eq!(session_name(bad), Err(LENGTH), "{bad:?}");
        }
    }

    #[test]
    fn hidden_characters_are_refused_at_each_place() {
        for hidden in [
            '\n', '\r', '\t', '\0', '\u{1b}', '\u{7f}', '\u{85}', '\u{ad}', '\u{61c}', '\u{200b}', '\u{200d}',
            '\u{200e}', '\u{202e}', '\u{2028}', '\u{2029}', '\u{2060}', '\u{2066}', '\u{2800}', '\u{3164}',
            '\u{fe0f}', '\u{feff}', '\u{e0041}',
        ] {
            for bad in [format!("a{hidden}b"), format!("{hidden}ab"), format!("ab{hidden}")] {
                assert_eq!(session_name(&bad), Err(HIDDEN), "{bad:?}");
            }
        }
    }
}
