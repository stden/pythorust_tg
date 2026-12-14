//! Length limits for text that leaves the process or is shown to people.
//!
//! Every helper names the unit it counts. None of them can split a UTF-8
//! sequence, so none of them panics on multi-byte input.
//!
//! * [`truncate_chars`] and [`ellipsize_chars`] count Unicode scalar values.
//! * [`truncate_bytes`] and [`tail_bytes`] count UTF-8 bytes, for byte budgets
//!   such as storage columns.
//! * [`truncate_utf16`], [`utf16_len`] and [`split_utf16`] count UTF-16 code
//!   units: the unit of Telegram entity offsets and of its message length limit.
//!
//! LLM token budgets are deliberately not here. They depend on the model's
//! tokenizer and belong to prompt construction, not to display text.

use std::num::NonZeroUsize;

/// Telegram's limit for one text message, in UTF-16 code units.
pub const TELEGRAM_MESSAGE_MAX_UTF16: usize = 4096;

/// [`TELEGRAM_MESSAGE_MAX_UTF16`] as a non-zero count, as [`split_utf16`] requires.
pub const TELEGRAM_MESSAGE_LIMIT: NonZeroUsize = match NonZeroUsize::new(TELEGRAM_MESSAGE_MAX_UTF16)
{
    Some(limit) => limit,
    None => panic!("the Telegram message limit is not zero"),
};

/// Longest prefix of `text` with at most `max_chars` Unicode scalar values.
pub fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_index, _)) => &text[..byte_index],
        None => text,
    }
}

/// Longest prefix of `text` that is at most `max_bytes` UTF-8 bytes long.
/// A limit that falls inside a character moves back to that character's start.
pub fn truncate_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Longest suffix of `text` that is at most `max_bytes` UTF-8 bytes long.
/// A limit that falls inside a character moves forward to the next character start.
pub fn tail_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Length of `text` in UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Longest prefix of `text` whose UTF-16 length is at most `max_units`.
/// A character is never split, so an astral character counts as two units.
pub fn truncate_utf16(text: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (byte_index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max_units {
            return &text[..byte_index];
        }
    }
    text
}

/// Shortens `text` to at most `max_chars` characters in total. When the text is
/// cut, `marker` (for example "..." or "…") is appended and counts toward the limit.
pub fn ellipsize_chars(text: &str, max_chars: usize, marker: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let marker_chars = marker.chars().count();
    if marker_chars >= max_chars {
        return truncate_chars(marker, max_chars).to_string();
    }
    format!(
        "{}{}",
        truncate_chars(text, max_chars - marker_chars),
        marker
    )
}

/// Shortens a display preview to at most `max_chars` characters, with `...` as the
/// marker. The marker counts toward the limit.
pub fn ellipsize(text: &str, max_chars: usize) -> String {
    ellipsize_chars(text, max_chars, "...")
}

/// Splits `text` into pieces of at most `max_units` UTF-16 code units. A piece ends
/// after the last line break that fits, or at the limit when no line break fits.
/// A single character wider than the limit is returned as its own piece.
pub fn split_utf16(text: &str, max_units: NonZeroUsize) -> Vec<&str> {
    let limit = max_units.get();
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let fitting = truncate_utf16(rest, limit);
        let cut = if fitting.len() == rest.len() {
            rest.len()
        } else if let Some(newline) = fitting.rfind('\n') {
            newline + 1
        } else if fitting.is_empty() {
            rest.chars().next().map_or(rest.len(), char::len_utf8)
        } else {
            fitting.len()
        };
        let (piece, remainder) = rest.split_at(cut);
        pieces.push(piece);
        rest = remainder;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one() -> NonZeroUsize {
        NonZeroUsize::MIN
    }

    #[test]
    fn test_truncate_chars_counts_scalar_values_not_bytes() {
        assert_eq!(truncate_chars("яяя", 2), "яя");
    }

    #[test]
    fn test_truncate_chars_returns_whole_text_within_limit() {
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[test]
    fn test_truncate_chars_handles_empty_input() {
        assert_eq!(truncate_chars("", 5), "");
    }

    #[test]
    fn test_truncate_chars_zero_limit_returns_empty() {
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[test]
    fn test_truncate_chars_keeps_emoji_whole() {
        assert_eq!(truncate_chars("a😀b", 2), "a😀");
    }

    #[test]
    fn test_truncate_bytes_backs_off_inside_cyrillic_character() {
        // Each "я" is two bytes; a limit of 7 bytes falls inside the fourth one.
        assert_eq!(truncate_bytes("яяяя", 7), "яяя");
    }

    #[test]
    fn test_truncate_bytes_exact_boundary_keeps_full_character() {
        assert_eq!(truncate_bytes("я", 2), "я");
    }

    #[test]
    fn test_truncate_bytes_regression_slice_at_8000_of_mixed_input() {
        // Byte 8000 is the second byte of a two-byte character, so a raw slice
        // there panics. The helper must return the 3999 whole characters before it.
        let text = format!("a{}", "я".repeat(4000));
        let cut = truncate_bytes(&text, 8000);
        assert_eq!(cut.len(), 7999);
        assert_eq!(cut.chars().count(), 4000);
        assert!(cut.starts_with("aя"));
    }

    #[test]
    fn test_truncate_bytes_handles_empty_input() {
        assert_eq!(truncate_bytes("", 0), "");
        assert_eq!(truncate_bytes("", 8), "");
    }

    #[test]
    fn test_tail_bytes_keeps_suffix_on_character_boundary() {
        assert_eq!(tail_bytes("aя", 2), "я");
    }

    #[test]
    fn test_tail_bytes_moves_past_partial_character() {
        // A suffix of 3 bytes would start inside the first "я", so it moves forward.
        assert_eq!(tail_bytes("яя", 3), "я");
    }

    #[test]
    fn test_tail_bytes_returns_whole_text_within_limit() {
        assert_eq!(tail_bytes("", 4), "");
        assert_eq!(tail_bytes("ok", 4), "ok");
    }

    #[test]
    fn test_utf16_len_counts_astral_characters_as_two_units() {
        assert_eq!(utf16_len("a😀я"), 4);
        assert_eq!(utf16_len(""), 0);
    }

    #[test]
    fn test_truncate_utf16_counts_astral_characters_as_two_units() {
        assert_eq!(truncate_utf16("😀😀", 3), "😀");
    }

    #[test]
    fn test_truncate_utf16_never_splits_surrogate_pair() {
        assert_eq!(truncate_utf16("a😀", 2), "a");
    }

    #[test]
    fn test_truncate_utf16_counts_cyrillic_as_one_unit() {
        assert_eq!(truncate_utf16("яяя", 2), "яя");
    }

    #[test]
    fn test_ellipsize_keeps_three_dots_inside_the_limit() {
        assert_eq!(ellipsize("abcdefgh", 5), "ab...");
        assert_eq!(ellipsize("abcde", 5), "abcde");
    }

    #[test]
    fn test_ellipsize_cuts_cyrillic_by_characters() {
        assert_eq!(ellipsize("привет мир", 6), "при...");
    }

    #[test]
    fn test_ellipsize_chars_marker_counts_toward_limit() {
        assert_eq!(ellipsize_chars("abcdefgh", 5, "..."), "ab...");
    }

    #[test]
    fn test_ellipsize_chars_returns_text_unchanged_when_short() {
        assert_eq!(ellipsize_chars("abc", 5, "..."), "abc");
    }

    #[test]
    fn test_ellipsize_chars_marker_longer_than_limit_is_cut() {
        assert_eq!(ellipsize_chars("abcdef", 2, "..."), "..");
    }

    #[test]
    fn test_ellipsize_chars_handles_cyrillic_and_emoji() {
        assert_eq!(ellipsize_chars("привет мир", 6, "…"), "приве…");
        assert_eq!(ellipsize_chars("😀😀😀😀", 3, "…"), "😀😀…");
    }

    #[test]
    fn test_split_utf16_keeps_text_that_fits_in_one_piece() {
        assert_eq!(
            split_utf16("short", NonZeroUsize::new(10).unwrap()),
            vec!["short"]
        );
    }

    #[test]
    fn test_split_utf16_empty_input_yields_no_pieces() {
        assert!(split_utf16("", one()).is_empty());
    }

    #[test]
    fn test_split_utf16_prefers_line_breaks() {
        let pieces = split_utf16("aaa\nbbb\nccc", NonZeroUsize::new(7).unwrap());
        assert_eq!(pieces, vec!["aaa\n", "bbb\nccc"]);
    }

    #[test]
    fn test_split_utf16_never_exceeds_limit_and_loses_no_text() {
        let text = "я😀".repeat(50);
        let limit = NonZeroUsize::new(10).unwrap();
        let pieces = split_utf16(&text, limit);
        assert!(pieces.iter().all(|piece| utf16_len(piece) <= 10));
        assert_eq!(pieces.concat(), text);
    }

    #[test]
    fn test_split_utf16_emits_oversized_character_alone() {
        assert_eq!(split_utf16("😀😀", one()), vec!["😀", "😀"]);
    }
}
