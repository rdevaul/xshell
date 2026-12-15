//! Making text that xshell did not write safe to show on a terminal.
//!
//! Text from a model, a provider, a remote daemon or a file name can hold
//! control sequences that move the cursor, write the clipboard or hide what
//! follows, and characters that reorder or hide the text around them (F22).
//! Every crate that prints such text, or builds a message from it, uses the
//! functions here so the rules are the same at each place.

/// Render untrusted text for one line of a security-sensitive display, such
/// as an approval prompt or a label.
///
/// Every control character is rendered as a visible escape rather than parsing
/// terminal sequences. This distinction is security-sensitive: printable bytes
/// inside an OSC/DCS sequence can still be shell syntax, so removing the whole
/// sequence would make the prompt differ from the command that is executed.
/// Newlines, tabs, bidirectional controls, and invisible formatting characters
/// are escaped as well so the displayed text occupies exactly one line and
/// shows everything it holds.
pub fn escape_for_prompt(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            value if value.is_control() || is_invisible_format(value) => {
                out.push_str(&format!("\\u{{{:x}}}", u32::from(value)));
            }
            value => out.push(value),
        }
    }
    out
}

/// Remove what could change a terminal's state from text of any length, and
/// keep its lines: control characters other than tab and newline, and the
/// characters [`is_display_hazard`] names.
///
/// What a control sequence held stays as plain text (`ESC [ 3 1 m` becomes
/// `[31m`), which is harmless and shows that something was there. Use this
/// for a message built from untrusted text, such as a provider's error body.
pub fn strip_terminal_controls(input: &str) -> String {
    input
        .chars()
        .filter(|character| !is_terminal_hazard(*character))
        .collect()
}

/// Whether `character` must not reach a terminal inside running text: a
/// control character other than tab and newline, or a display hazard.
pub fn is_terminal_hazard(character: char) -> bool {
    (character.is_control() && !matches!(character, '\t' | '\n')) || is_display_hazard(character)
}

/// A character that is not a control character but can still make running
/// text show something other than what it holds: the bidirectional
/// embeddings, overrides and isolates, which reorder the text around them;
/// the line and paragraph separators, which some terminals treat as a line
/// break; and the tag characters, which are invisible.
///
/// This is narrower than [`is_invisible_format`] on purpose. Text in many
/// scripts and most emoji sequences need the zero-width joiners, the
/// directional marks and the variation selectors, so running text keeps them.
pub fn is_display_hazard(character: char) -> bool {
    matches!(
        character,
        '\u{202a}'..='\u{202e}' // bidi embeddings and overrides
            | '\u{2066}'..='\u{2069}' // bidi isolates
            | '\u{2028}' | '\u{2029}' // line and paragraph separators
            | '\u{e0000}'..='\u{e007f}' // tag characters
    )
}

/// A character that shows nothing, or changes the order of what is shown.
/// A one-line security display escapes every one of these.
pub fn is_invisible_format(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}' // soft hyphen
            | '\u{061c}' // Arabic letter mark
            | '\u{115f}' | '\u{1160}' // Hangul fillers
            | '\u{180b}'..='\u{180f}' // Mongolian selectors and vowel separator
            | '\u{200b}'..='\u{200f}' // zero-width space/joiners, LRM/RLM
            | '\u{2028}' | '\u{2029}' // line and paragraph separators
            | '\u{202a}'..='\u{202e}' // bidi embeddings and overrides
            | '\u{2060}'..='\u{2064}' // word joiner, invisible operators
            | '\u{2066}'..='\u{206f}' // bidi isolates, deprecated format characters
            | '\u{3164}' | '\u{ffa0}' // Hangul fillers
            | '\u{fe00}'..='\u{fe0f}' // variation selectors
            | '\u{feff}' // BOM / zero-width no-break space
            | '\u{fff9}'..='\u{fffb}' // interlinear annotation
            | '\u{1bca0}'..='\u{1bca3}' // shorthand format controls
            | '\u{1d173}'..='\u{1d17a}' // musical format controls
            | '\u{e0000}'..='\u{e007f}' // tag characters
            | '\u{e0100}'..='\u{e01ef}' // variation selectors supplement
    )
}

/// Whether `value` can be shown as a label as it stands: it is not empty, is
/// at most `max_bytes` long, and holds no control or invisible character.
///
/// A client checks the names a daemon reports with this before it shows them.
pub fn is_plain_label(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && !value
            .chars()
            .any(|character| character.is_control() || is_invisible_format(character))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_line_shows_every_control_and_invisible_character() {
        assert_eq!(
            escape_for_prompt("a\x1b]0;t\x07b\nc\td\\"),
            "a\\u{1b}]0;t\\u{7}b\\nc\\td\\\\"
        );
        // Each of these shows nothing or reorders what follows.
        for character in [
            '\u{00ad}',
            '\u{061c}',
            '\u{115f}',
            '\u{180e}',
            '\u{200b}',
            '\u{200f}',
            '\u{2028}',
            '\u{2029}',
            '\u{202e}',
            '\u{2066}',
            '\u{3164}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{e0041}',
            '\u{e0100}',
            '\u{9b}',
        ] {
            let escaped = escape_for_prompt(&format!("rm{character}x"));
            assert_eq!(
                escaped,
                format!("rm\\u{{{:x}}}x", u32::from(character)),
                "U+{:04X} must be escaped",
                u32::from(character)
            );
        }
        assert_eq!(escape_for_prompt("plain é 漢 text"), "plain é 漢 text");
    }

    #[test]
    fn running_text_loses_controls_and_reordering_and_keeps_its_lines() {
        assert_eq!(
            strip_terminal_controls("one\x1b[31m\ntwo\tthree\x07\u{9b}\r"),
            "one[31m\ntwo\tthree"
        );
        assert_eq!(
            strip_terminal_controls("a\u{202e}b\u{2066}c\u{2028}d\u{e0041}e"),
            "abcde"
        );
        // Joiners, directional marks and variation selectors are part of
        // ordinary text.
        let kept = "👩\u{200d}💻 ❤\u{fe0f} \u{200f}عربى\u{200c}";
        assert_eq!(strip_terminal_controls(kept), kept);
    }

    #[test]
    fn a_plain_label_holds_nothing_hidden() {
        assert!(is_plain_label("build-host.example", 64));
        assert!(is_plain_label("café", 64));
        assert!(!is_plain_label("", 64));
        assert!(!is_plain_label("abcde", 4));
        assert!(!is_plain_label("a\x1bb", 64));
        assert!(!is_plain_label("a\nb", 64));
        assert!(!is_plain_label("a\u{202e}b", 64));
        assert!(!is_plain_label("a\u{200b}b", 64));
    }
}
