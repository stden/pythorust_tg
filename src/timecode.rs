//! Media timecodes: `90`, `1:30`, `01:02:03.5` or `00:00:12,250` to seconds, and back.

/// Why a timecode was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimecodeError {
    #[error("timecode is empty")]
    Empty,
    #[error(
        "timecode must be SS, MM:SS or HH:MM:SS with digits only (fraction in the last field)"
    )]
    Malformed,
    #[error("minutes and seconds must be below 60, and the value must be finite and not negative")]
    OutOfRange,
}

/// Parses a timecode into seconds. A comma is accepted as the decimal separator.
pub fn parse_timecode(text: &str) -> Result<f64, TimecodeError> {
    let normalized = text.trim().replace(',', ".");
    if normalized.is_empty() {
        return Err(TimecodeError::Empty);
    }
    let fields: Vec<&str> = normalized.split(':').collect();
    if fields.len() > 3 {
        return Err(TimecodeError::Malformed);
    }
    // Fields are read from the seconds end. Only the seconds field may carry a fraction, and
    // minutes and seconds are bounded whenever the timecode has more than one field.
    let bounded = fields.len() > 1;
    let mut total = 0.0;
    let mut unit_seconds = 1.0;
    for (position, field) in fields.iter().rev().enumerate() {
        let value = if position == 0 {
            parse_fraction(field)?
        } else {
            f64::from(parse_whole(field)?)
        };
        let is_hours = position == 2;
        if bounded && !is_hours && value >= 60.0 {
            return Err(TimecodeError::OutOfRange);
        }
        total += value * unit_seconds;
        unit_seconds *= 60.0;
    }
    Ok(total)
}

/// Seconds field: digits with an optional decimal point and at least one digit.
fn parse_fraction(text: &str) -> Result<f64, TimecodeError> {
    let has_digit = text.bytes().any(|byte| byte.is_ascii_digit());
    let digits_and_point = text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.');
    if !has_digit || !digits_and_point {
        return Err(TimecodeError::Malformed);
    }
    text.parse().map_err(|_| TimecodeError::Malformed)
}

/// Minutes or hours field: digits only.
fn parse_whole(text: &str) -> Result<u32, TimecodeError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TimecodeError::Malformed);
    }
    text.parse().map_err(|_| TimecodeError::Malformed)
}

/// Formats `seconds` as `HH:MM:SS`, or `HH:MM:SS.mmm` when there is a millisecond part.
pub fn format_timecode(seconds: f64) -> Result<String, TimecodeError> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(TimecodeError::OutOfRange);
    }
    let total_ms = (seconds * 1000.0).round_ties_even() as u64;
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms % 3_600_000) / 60_000;
    let secs = (total_ms % 60_000) / 1_000;
    let millis = total_ms % 1_000;
    let base = format!("{hours:02}:{minutes:02}:{secs:02}");
    if millis == 0 {
        return Ok(base);
    }
    Ok(format!("{base}.{millis:03}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_timecode_accepts_plain_seconds() {
        assert_eq!(parse_timecode("90"), Ok(90.0));
        assert_eq!(parse_timecode("12,5"), Ok(12.5));
    }

    #[test]
    fn test_parse_timecode_accepts_minutes_and_seconds() {
        assert_eq!(parse_timecode("1:30"), Ok(90.0));
        assert_eq!(parse_timecode("01:30.5"), Ok(90.5));
    }

    #[test]
    fn test_parse_timecode_accepts_hours_minutes_seconds() {
        assert_eq!(parse_timecode("01:02:03.5"), Ok(3723.5));
        assert_eq!(parse_timecode("100:00:00"), Ok(360_000.0));
    }

    #[test]
    fn test_parse_timecode_rejects_seconds_of_sixty_or_more() {
        assert_eq!(parse_timecode("1:60"), Err(TimecodeError::OutOfRange));
    }

    #[test]
    fn test_parse_timecode_rejects_minutes_of_sixty_or_more() {
        assert_eq!(parse_timecode("1:60:00"), Err(TimecodeError::OutOfRange));
    }

    #[test]
    fn test_parse_timecode_rejects_negative_value() {
        assert_eq!(parse_timecode("-5"), Err(TimecodeError::Malformed));
    }

    #[test]
    fn test_parse_timecode_rejects_nan_and_infinity() {
        assert_eq!(parse_timecode("nan"), Err(TimecodeError::Malformed));
        assert_eq!(parse_timecode("inf"), Err(TimecodeError::Malformed));
    }

    #[test]
    fn test_parse_timecode_rejects_blank_input() {
        assert_eq!(parse_timecode("   "), Err(TimecodeError::Empty));
    }

    #[test]
    fn test_parse_timecode_rejects_empty_field() {
        assert_eq!(parse_timecode("1::30"), Err(TimecodeError::Malformed));
    }

    #[test]
    fn test_parse_timecode_rejects_more_than_three_fields() {
        assert_eq!(parse_timecode("1:2:3:4"), Err(TimecodeError::Malformed));
    }

    #[test]
    fn test_format_timecode_omits_zero_milliseconds() {
        assert_eq!(format_timecode(3723.0).as_deref(), Ok("01:02:03"));
    }

    #[test]
    fn test_format_timecode_appends_milliseconds() {
        assert_eq!(format_timecode(3723.5).as_deref(), Ok("01:02:03.500"));
    }

    #[test]
    fn test_format_timecode_rejects_negative_and_non_finite_values() {
        assert_eq!(format_timecode(-1.0), Err(TimecodeError::OutOfRange));
        assert_eq!(format_timecode(f64::NAN), Err(TimecodeError::OutOfRange));
        assert_eq!(
            format_timecode(f64::INFINITY),
            Err(TimecodeError::OutOfRange)
        );
    }

    #[test]
    fn test_format_timecode_round_trips_through_parse() {
        let text = format_timecode(59.25).unwrap();

        assert_eq!(parse_timecode(&text), Ok(59.25));
    }
}
