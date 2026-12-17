//! Secret comparison whose timing does not reveal where the first mismatch is.

/// Compares two byte strings in time that depends only on their lengths.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_eq_accepts_equal_bytes() {
        assert!(constant_time_eq(b"alpha-key-001", b"alpha-key-001"));
    }

    #[test]
    fn test_constant_time_eq_rejects_same_length_mismatch() {
        assert!(!constant_time_eq(b"alpha-key-001", b"alpha-key-002"));
    }

    #[test]
    fn test_constant_time_eq_rejects_different_length() {
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn test_constant_time_eq_accepts_two_empty_inputs() {
        assert!(constant_time_eq(b"", b""));
    }
}
