/// Largest complete UTF-8 prefix within a byte limit.
pub fn prefix_bytes(s: &str, bytes: usize) -> &str {
    &s[..s.floor_char_boundary(bytes)]
}
/// Largest complete UTF-8 suffix within a byte limit.
pub fn suffix_bytes(s: &str, bytes: usize) -> &str {
    &s[s.ceil_char_boundary(s.len().saturating_sub(bytes))..]
}
/// Truncate display text in Unicode scalar values.
pub fn prefix_chars(s: &str, count: usize) -> &str {
    s.char_indices().nth(count).map_or(s, |(end, _)| &s[..end])
}
/// Plain text only. Stay within 4096 characters and conservatively cap UTF-16
/// units too (Telegram measures entity offsets in UTF-16). No markup repair.
pub fn telegram_chunks(mut s: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if s.is_empty() {
            return None;
        }
        let mut units = 0;
        let end = s
            .char_indices()
            .find_map(|(i, c)| {
                units += c.len_utf16();
                (units > 4096).then_some(i)
            })
            .unwrap_or(s.len());
        let (chunk, rest) = s.split_at(end);
        s = rest;
        Some(chunk)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_prefix_does_not_split_code_point() {
        let regression = format!("a{}", "я".repeat(4000));
        assert_eq!(prefix_bytes(&regression, 8000).len(), 7999);
        for (s, n, start, end) in [
            ("", 1, "", ""),
            ("abc", 2, "ab", "bc"),
            ("aя", 2, "a", "я"),
            ("😁", 3, "", ""),
            ("😁", 4, "😁", "😁"),
            ("яa", 0, "", ""),
        ] {
            assert_eq!(prefix_bytes(s, n), start);
            assert_eq!(suffix_bytes(s, n), end);
        }
        assert_eq!(prefix_chars("я😁x", 2), "я😁");
    }
    #[test]
    fn test_telegram_chunks_preserve_unicode_and_utf16_budget() {
        let s = format!("{}😁я{}", "x".repeat(4095), "а".repeat(4095));
        let parts: Vec<_> = telegram_chunks(&s).collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|s| s.encode_utf16().count() <= 4096));
        assert_eq!(parts.concat(), s);
        assert_eq!(telegram_chunks("").count(), 0);
    }

    #[test]
    fn test_utf16_boundary_and_prefix_suffix_extremes() {
        // 2048 emojis == 4096 UTF-16 units exactly; 2049 must split cleanly.
        let exact = "😁".repeat(2048);
        assert_eq!(
            telegram_chunks(&exact).collect::<Vec<_>>(),
            vec![exact.as_str()]
        );

        let over = "😁".repeat(2049);
        let split: Vec<_> = telegram_chunks(&over).collect();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].encode_utf16().count(), 4096);
        assert_eq!(split[1], "😁");

        let mixed = "Hello Привет 你好 😁!".repeat(350);
        let parts: Vec<_> = telegram_chunks(&mixed).collect();
        assert!(parts.len() >= 2);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 4096));
        assert_eq!(parts.concat(), mixed);

        let sample = "aя😁";
        assert_eq!(prefix_bytes(sample, 0), "");
        assert_eq!(suffix_bytes(sample, 0), "");
        assert_eq!(prefix_bytes(sample, 100), sample);
        assert_eq!(suffix_bytes(sample, 100), sample);
        assert_eq!(prefix_chars(sample, 0), "");
        assert_eq!(prefix_chars(sample, 100), sample);
    }
}
