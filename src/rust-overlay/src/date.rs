//! Date parsing and formatting.
//!
//! The overlay text is always the zero padded `MM/DD/YYYY` form, but the input
//! can come from a CLI flag or from the leading date of a recording filename
//! such as `2025-01-21_19-50-09.mp4`.

/// The canonical overlay text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Date {
    pub year: u32,
    pub month: u32,
    pub day: u32,
}

impl Date {
    pub fn new(year: u32, month: u32, day: u32) -> Option<Self> {
        if year == 0 || !(1..=12).contains(&month) || day == 0 {
            return None;
        }
        if day > days_in_month(year, month) {
            return None;
        }
        Some(Date { year, month, day })
    }

    /// `MM/DD/YYYY`
    pub fn text(&self) -> String {
        format!("{:02}/{:02}/{:04}", self.month, self.day, self.year)
    }
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn parse_u32(value: &str) -> Option<u32> {
    if value.is_empty() || value.len() > 4 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Parse an explicit date from the CLI.
///
/// Accepts `MM/DD/YYYY`, `M/D/YYYY`, `YYYY-MM-DD`, `YYYY_MM_DD` and
/// `YYYYMMDD`. `/` and `-` separated values are disambiguated by the position
/// of the four digit year.
pub fn parse(input: &str) -> Result<Date, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty date".into());
    }

    if input.len() == 8 && input.bytes().all(|b| b.is_ascii_digit()) {
        let year = parse_u32(&input[0..4]).ok_or_else(|| format!("invalid date: {input}"))?;
        let month = parse_u32(&input[4..6]).ok_or_else(|| format!("invalid date: {input}"))?;
        let day = parse_u32(&input[6..8]).ok_or_else(|| format!("invalid date: {input}"))?;
        return Date::new(year, month, day).ok_or_else(|| format!("invalid date: {input}"));
    }

    let parts: Vec<&str> = input
        .split(|c| c == '/' || c == '-' || c == '.')
        .filter(|part| !part.is_empty())
        .collect();

    if parts.len() != 3 {
        return Err(format!(
            "invalid date {input:?}, expected MM/DD/YYYY or YYYY-MM-DD"
        ));
    }

    let a = parse_u32(parts[0]).ok_or_else(|| format!("invalid date: {input}"))?;
    let b = parse_u32(parts[1]).ok_or_else(|| format!("invalid date: {input}"))?;
    let c = parse_u32(parts[2]).ok_or_else(|| format!("invalid date: {input}"))?;

    let (year, month, day) = if parts[0].len() == 4 {
        (a, b, c)
    } else {
        (c, a, b)
    };

    Date::new(year, month, day).ok_or_else(|| format!("invalid date: {input}"))
}

/// Pull the leading date out of a filename, matching the existing app's
/// `2025-01-21_19-50-09.mp4` convention.
pub fn from_filename(filename: &str) -> Option<Date> {
    let stem = filename.rsplit('/').next().unwrap_or(filename);
    let head = stem.split('_').next().unwrap_or(stem);

    // Prefer a strict `YYYY-MM-DD` prefix so we never misread odd filenames.
    let bytes = head.as_bytes();
    if bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        let year = parse_u32(&head[0..4])?;
        let month = parse_u32(&head[5..7])?;
        let day = parse_u32(&head[8..10])?;
        return Date::new(year, month, day);
    }

    // Fall back to a general parse of the head token.
    parse(head).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_zero_padded() {
        assert_eq!(Date::new(2025, 1, 21).unwrap().text(), "01/21/2025");
    }

    #[test]
    fn parses_common_forms() {
        let expected = Date::new(2025, 1, 21).unwrap();
        assert_eq!(parse("01/21/2025").unwrap(), expected);
        assert_eq!(parse("1/21/2025").unwrap(), expected);
        assert_eq!(parse("2025-01-21").unwrap(), expected);
        assert_eq!(parse("20250121").unwrap(), expected);
    }

    #[test]
    fn parses_filename_date() {
        let date = from_filename("2025-01-21_19-50-09.mp4").unwrap();
        assert_eq!(date.text(), "01/21/2025");
    }

    #[test]
    fn rejects_impossible_dates() {
        assert!(parse("02/30/2025").is_err());
        assert!(parse("13/01/2025").is_err());
        assert!(Date::new(2024, 2, 29).is_some());
    }
}
