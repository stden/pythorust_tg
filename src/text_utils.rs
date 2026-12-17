//! Text helpers: character-safe truncation and Telegram MarkdownV2 escaping.

/// Characters that Telegram MarkdownV2 requires to be escaped with a preceding backslash.
const MARKDOWN_V2_RESERVED: &[char] = &[
    '_', '*', '[', ']', '(', ')', '~', '`', '>', '#', '+', '-', '=', '|', '{', '}', '.', '!', '\\',
];

/// Keeps the first `count` characters of `text`. Never splits a UTF-8 sequence.
pub fn keep_first_chars(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Keeps the last `count` characters of `text`. Never splits a UTF-8 sequence.
pub fn keep_last_chars(text: &str, count: usize) -> &str {
    if count == 0 {
        return "";
    }
    match text.char_indices().rev().nth(count - 1) {
        Some((start, _)) => &text[start..],
        None => text,
    }
}

/// Escapes every character that Telegram MarkdownV2 reserves, so the text can be sent verbatim.
pub fn escape_markdown_v2(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if MARKDOWN_V2_RESERVED.contains(&character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Normalizes a title for comparison: lowercase, every non-alphanumeric character (punctuation,
/// emoji) becomes a space, and runs of whitespace collapse to one space.
pub fn normalize_title(title: &str) -> String {
    let spaced: String = title
        .chars()
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect();
    spaced
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_title_ignores_case_punctuation_and_emoji() {
        assert_eq!(normalize_title("  Pay RENT!!  🏠 "), "pay rent");
    }

    #[test]
    fn test_normalize_title_keeps_unicode_letters() {
        assert_eq!(normalize_title("Оплатить   аренду"), "оплатить аренду");
    }

    #[test]
    fn test_normalize_title_returns_empty_text_for_symbols_only() {
        assert_eq!(normalize_title("!!! 🏠"), "");
    }

    #[test]
    fn test_keep_first_chars_counts_characters_not_bytes() {
        assert_eq!(keep_first_chars("привет мир", 6), "привет");
    }

    #[test]
    fn test_keep_first_chars_returns_whole_text_when_short() {
        assert_eq!(keep_first_chars("ok", 10), "ok");
    }

    #[test]
    fn test_keep_last_chars_counts_characters_not_bytes() {
        assert_eq!(keep_last_chars("привет мир", 3), "мир");
    }

    #[test]
    fn test_keep_last_chars_accepts_counts_larger_than_the_text() {
        assert_eq!(keep_last_chars("猫🐾", 3), "猫🐾");
        assert_eq!(keep_last_chars("", 1), "");
    }

    #[test]
    fn test_keep_last_chars_returns_empty_text_for_zero() {
        assert_eq!(keep_last_chars("abc", 0), "");
    }

    #[test]
    fn test_escape_markdown_v2_escapes_reserved_characters() {
        assert_eq!(escape_markdown_v2("1.5 * (x_y)!"), r"1\.5 \* \(x\_y\)\!");
    }

    #[test]
    fn test_escape_markdown_v2_escapes_every_reserved_character() {
        for &character in MARKDOWN_V2_RESERVED {
            assert_eq!(
                escape_markdown_v2(&character.to_string()),
                format!("\\{character}")
            );
        }
    }

    #[test]
    fn test_escape_markdown_v2_escapes_backslash() {
        assert_eq!(escape_markdown_v2(r"a\b"), r"a\\b");
    }

    #[test]
    fn test_escape_markdown_v2_keeps_plain_text() {
        assert_eq!(escape_markdown_v2("hello world"), "hello world");
    }
}
