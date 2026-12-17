//! Calendar-date parsing for the notations used in everyday documents and bank exports.

use chrono::NaiveDate;

/// Four-digit-year notations accepted by [`parse_date`], tried in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateNotation {
    DayMonthYearDots,
    DayMonthYearSlashes,
    DayMonthYearDashes,
    YearMonthDayDashes,
    YearMonthDaySlashes,
}

const NOTATIONS: [DateNotation; 5] = [
    DateNotation::DayMonthYearDots,
    DateNotation::DayMonthYearSlashes,
    DateNotation::DayMonthYearDashes,
    DateNotation::YearMonthDayDashes,
    DateNotation::YearMonthDaySlashes,
];

impl DateNotation {
    fn format(self) -> &'static str {
        match self {
            Self::DayMonthYearDots => "%d.%m.%Y",
            Self::DayMonthYearSlashes => "%d/%m/%Y",
            Self::DayMonthYearDashes => "%d-%m-%Y",
            Self::YearMonthDayDashes => "%Y-%m-%d",
            Self::YearMonthDaySlashes => "%Y/%m/%d",
        }
    }
}

/// Parses `text` as a calendar date. Accepts `DD.MM.YYYY`, `DD/MM/YYYY`, `DD-MM-YYYY`,
/// `YYYY-MM-DD`, `YYYY/MM/DD` and `DD.MM.YY`, where two-digit years below 50 mean 20xx and the
/// rest 19xx. Fields must be zero-padded and the date must exist in the calendar.
pub fn parse_date(text: &str) -> Option<NaiveDate> {
    NOTATIONS
        .iter()
        .find_map(|notation| parse_exact(text, notation.format()))
        .or_else(|| parse_dotted_short_year(text))
}

/// Parses `text` with `format` and keeps the date only when formatting it again gives back
/// `text` exactly. That rejects unpadded fields and years read from too few digits.
fn parse_exact(text: &str, format: &str) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(text, format).ok()?;
    (date.format(format).to_string() == text).then_some(date)
}

/// `DD.MM.YY`: years below 50 mean 20xx, the rest 19xx.
fn parse_dotted_short_year(text: &str) -> Option<NaiveDate> {
    let (day_month, short_year) = text.rsplit_once('.')?;
    if short_year.len() != 2 || !short_year.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let year: i32 = short_year.parse().ok()?;
    let century = if year < 50 { 2000 } else { 1900 };
    let full = format!("{day_month}.{}", century + year);
    parse_exact(&full, DateNotation::DayMonthYearDots.format())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_date_accepts_day_first_dotted_notation() {
        assert_eq!(
            parse_date("31.12.2026"),
            NaiveDate::from_ymd_opt(2026, 12, 31)
        );
    }

    #[test]
    fn test_parse_date_accepts_slashed_and_dashed_day_first_notations() {
        let expected = NaiveDate::from_ymd_opt(2026, 3, 7);

        assert_eq!(parse_date("07/03/2026"), expected);
        assert_eq!(parse_date("07-03-2026"), expected);
    }

    #[test]
    fn test_parse_date_accepts_year_first_notations() {
        let expected = NaiveDate::from_ymd_opt(2026, 3, 7);

        assert_eq!(parse_date("2026-03-07"), expected);
        assert_eq!(parse_date("2026/03/07"), expected);
    }

    #[test]
    fn test_parse_date_expands_two_digit_year_below_fifty_to_2000s() {
        assert_eq!(parse_date("01.02.26"), NaiveDate::from_ymd_opt(2026, 2, 1));
    }

    #[test]
    fn test_parse_date_expands_two_digit_year_from_fifty_to_1900s() {
        assert_eq!(parse_date("01.02.75"), NaiveDate::from_ymd_opt(1975, 2, 1));
    }

    #[test]
    fn test_parse_date_rejects_impossible_calendar_day() {
        assert_eq!(parse_date("31.02.2026"), None);
    }

    #[test]
    fn test_parse_date_rejects_unpadded_day() {
        assert_eq!(parse_date("1.2.2026"), None);
    }

    #[test]
    fn test_parse_date_rejects_free_text() {
        assert_eq!(parse_date("tomorrow"), None);
    }
}
