//! Terminal-safe rendering helpers for untrusted registry and manifest text.

use std::borrow::Cow;

/// Strip Unicode formatting characters while preserving terminal styling
/// emitted by trusted formatters.
pub fn strip_formatting(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    if text.chars().any(is_format_character) {
        Cow::Owned(
            text.chars()
                .filter(|ch| !is_format_character(*ch))
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

/// Strip control and Unicode formatting characters before displaying text,
/// preserving newlines and tabs for multi-line output.
pub fn sanitize(text: &str) -> Cow<'_, str> {
    if is_safe_ascii::<true>(text) {
        return Cow::Borrowed(text);
    }
    if text
        .chars()
        .any(|ch| is_format_character(ch) || ch.is_control() && ch != '\n' && ch != '\t')
    {
        Cow::Owned(
            text.chars()
                .filter(|ch| {
                    !is_format_character(*ch) && (!ch.is_control() || *ch == '\n' || *ch == '\t')
                })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

/// Strip every control and Unicode formatting character from a single-line
/// terminal field.
pub fn sanitize_inline(text: &str) -> Cow<'_, str> {
    if needs_inline_sanitization(text) {
        Cow::Owned(
            text.chars()
                .filter(|ch| !ch.is_control() && !is_format_character(*ch))
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether a single-line terminal field needs sanitization.
pub fn needs_inline_sanitization(text: &str) -> bool {
    !is_safe_ascii::<false>(text)
        && text
            .chars()
            .any(|ch| ch.is_control() || is_format_character(ch))
}

#[inline]
fn is_safe_ascii<const MULTILINE: bool>(text: &str) -> bool {
    text.bytes().all(|byte| {
        byte.is_ascii()
            && (!byte.is_ascii_control() || MULTILINE && (byte == b'\n' || byte == b'\t'))
    })
}

/// Spell out control, Unicode formatting and other invisible characters, so
/// untrusted text is shown safely without hiding that they are there. Takes a
/// single line: a newline is escaped too, and only a tab is kept.
pub fn escape(line: &str) -> Cow<'_, str> {
    let is_hidden = |at: usize, ch: char| {
        ch.is_control() && ch != '\t'
            || is_format_character(ch)
            || is_invisible_character(ch)
            || is_variation_selector(ch) && !is_in_emoji(line, at)
    };
    if !line.char_indices().any(|(at, ch)| is_hidden(at, ch)) {
        return Cow::Borrowed(line);
    }
    let mut escaped = String::with_capacity(line.len() + 8);
    for (at, ch) in line.char_indices() {
        match ch {
            '\r' | '\n' => escaped.extend(ch.escape_default()),
            _ if is_hidden(at, ch) => escaped.extend(ch.escape_unicode()),
            _ => escaped.push(ch),
        }
    }
    Cow::Owned(escaped)
}

/// The two that pick between the text and the emoji form of a symbol.
fn is_variation_selector(ch: char) -> bool {
    matches!(ch, '\u{FE0E}' | '\u{FE0F}')
}

/// Whether the variation selector at byte `at` follows a symbol that has an
/// emoji form. Elsewhere it is invisible, and JavaScript takes it as part of a
/// name, so `safe` and `safe\u{FE0F}` would look the same. U+2139 is a letter,
/// so it can end such a name and is left out.
fn is_in_emoji(line: &str, at: usize) -> bool {
    match line[..at].chars().next_back() {
        // Keycaps: the enclosing square that follows is visible.
        Some('0'..='9' | '#' | '*') => line[at..].chars().nth(1) == Some('\u{20E3}'),
        Some(base) => matches!(
            base,
            '\u{00A9}'
                | '\u{00AE}'
                | '\u{203C}'
                | '\u{2049}'
                | '\u{2122}'
                | '\u{2194}'..='\u{21AA}'
                | '\u{231A}'..='\u{23FF}'
                | '\u{24C2}'
                | '\u{25AA}'..='\u{27BF}'
                | '\u{2934}'..='\u{2935}'
                | '\u{2B05}'..='\u{2B55}'
                | '\u{3030}'
                | '\u{303D}'
                | '\u{3297}'
                | '\u{3299}'
                | '\u{1F000}'..='\u{1FAFF}'
        ),
        None => false,
    }
}

/// Characters outside the format category that also render as nothing or
/// break a line. U+FE0E and U+FE0F are left out: see `is_in_emoji`.
fn is_invisible_character(ch: char) -> bool {
    matches!(
        ch,
        '\u{034F}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180D}'
            | '\u{180F}'
            | '\u{2028}'..='\u{2029}'
            | '\u{2065}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0D}'
            | '\u{FFA0}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

fn is_format_character(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}',
    )
}

#[cfg(test)]
mod tests {
    use super::{escape, sanitize, sanitize_inline, strip_formatting};
    use std::borrow::Cow;

    #[test]
    fn escape_spells_out_hidden_characters() {
        assert_eq!(escape("\u{1b}[2Jx\r"), "\\u{1b}[2Jx\\r");
        assert_eq!(escape("a\u{202e}b\u{9b}"), "a\\u{202e}b\\u{9b}");
        assert_eq!(escape("a\nb\u{2028}c"), "a\\nb\\u{2028}c");
        assert_eq!(escape("\u{3164}\u{e0101}"), "\\u{3164}\\u{e0101}");
        assert_eq!(escape("\u{180b}\u{180f}"), "\\u{180b}\\u{180f}");
    }

    #[test]
    fn escape_borrows_ordinary_text() {
        for text in [
            "\tconst s = 'héllo ❤\u{fe0f}';",
            "1\u{fe0f}\u{20e3} ©\u{fe0e} 🖥\u{fe0f}",
        ] {
            assert!(matches!(escape(text), Cow::Borrowed(t) if t == text));
        }
    }

    #[test]
    fn escape_spells_out_variation_selectors_outside_emoji() {
        assert_eq!(escape("safe\u{fe0f}()"), "safe\\u{fe0f}()");
        assert_eq!(escape("a1\u{fe0e} = 1"), "a1\\u{fe0e} = 1");
        assert_eq!(escape("\u{fe0f}"), "\\u{fe0f}");
        assert_eq!(escape("❤\u{fe0f}\u{fe0f}"), "❤\u{fe0f}\\u{fe0f}");
        assert_eq!(escape("e\u{301}\u{fe0f}"), "e\u{301}\\u{fe0f}");
    }

    #[test]
    fn strips_unicode_format_characters() {
        let text = "safe\u{00AD}\u{202E}\u{2066}\u{E0020}text";
        assert_eq!(sanitize(text), "safetext");
        assert_eq!(sanitize_inline(text), "safetext");
        assert_eq!(strip_formatting(text), "safetext");
    }

    #[test]
    fn multiline_sanitizer_preserves_newlines_and_tabs() {
        let text = "safe\n\ttext";
        assert_eq!(sanitize(text), text);
        assert_eq!(sanitize_inline(text), "safetext");
    }

    #[test]
    fn borrows_text_that_does_not_need_sanitizing() {
        assert!(matches!(sanitize("safe text"), Cow::Borrowed(_)));
        assert!(matches!(sanitize_inline("safe text"), Cow::Borrowed(_)));
    }
}
