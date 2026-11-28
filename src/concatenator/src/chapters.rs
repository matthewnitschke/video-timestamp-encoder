//! Opt-in day chapters: one marker per consecutive run of clips from the same
//! calendar day, parsed from `YYYY-MM-DD...` in each input filename.

use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use ffmpeg::{format, Rational};

use crate::probe::InputInfo;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Day {
    year: u32,
    month: u32,
    day: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayChapter {
    pub title: String,
    /// Microseconds from the start of the output.
    pub start: i64,
    pub end: i64,
}

fn time_base() -> Rational {
    Rational::new(1, 1_000_000)
}

/// Build one chapter for each consecutive run of clips from the same day.
pub fn build(infos: &[InputInfo]) -> Result<Vec<DayChapter>> {
    let mut chapters = Vec::new();
    let mut cursor = 0.0f64;
    let mut current: Option<(Day, DayChapter)> = None;

    for info in infos {
        let (day, title) = parse_day(&info.path)?;
        if !info.duration.is_finite() || info.duration <= 0.0 {
            bail!(
                "cannot place a chapter for {}: unknown duration",
                info.path.display()
            );
        }
        let end_seconds = cursor + info.duration;
        let end = micros(end_seconds);

        match current.as_mut() {
            Some((current_day, chapter)) if *current_day == day => {
                chapter.end = end.max(chapter.start + 1);
            }
            _ => {
                if let Some((_, chapter)) = current.take() {
                    chapters.push(chapter);
                }
                let start = micros(cursor);
                current = Some((
                    day,
                    DayChapter {
                        title,
                        start,
                        end: end.max(start + 1),
                    },
                ));
            }
        }
        cursor = end_seconds;
    }

    if let Some((_, chapter)) = current {
        chapters.push(chapter);
    }
    Ok(chapters)
}

/// Add chapters to a muxer before `write_header()`.
pub fn write_chapters(
    output: &mut format::context::Output,
    chapters: &[DayChapter],
) -> Result<()> {
    let time_base = time_base();
    for (index, chapter) in chapters.iter().enumerate() {
        output
            .add_chapter(
                index as i64 + 1,
                time_base,
                chapter.start,
                chapter.end,
                &chapter.title,
            )
            .with_context(|| format!("adding chapter {:?}", chapter.title))?;
    }
    Ok(())
}

fn parse_day(path: &Path) -> Result<(Day, String)> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| anyhow!("{} has no UTF-8 filename", path.display()))?;
    let bytes = stem.as_bytes();

    for start in 0..bytes.len().saturating_sub(9) {
        let window = &bytes[start..start + 10];
        if window[4] != b'-' || window[7] != b'-' {
            continue;
        }
        if !window.iter().enumerate().all(|(index, byte)| {
            index == 4 || index == 7 || byte.is_ascii_digit()
        }) {
            continue;
        }
        let year = digits(window, 0, 4);
        let month = digits(window, 5, 2);
        let day = digits(window, 8, 2);
        if month == 0 || month > 12 || day == 0 || day > days_in_month(year, month) {
            continue;
        }
        let parsed = Day { year, month, day };
        return Ok((parsed, title(parsed)));
    }

    bail!(
        "{} does not contain a YYYY-MM-DD date for chapter naming",
        path.display()
    )
}

fn digits(bytes: &[u8], start: usize, length: usize) -> u32 {
    bytes[start..start + length]
        .iter()
        .fold(0, |value, byte| value * 10 + u32::from(*byte - b'0'))
}

fn title(day: Day) -> String {
    let suffix = match day.day % 100 {
        11..=13 => "th",
        _ => match day.day % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{} {}{}", MONTHS[(day.month - 1) as usize], day.day, suffix)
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
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn micros(seconds: f64) -> i64 {
    (seconds * 1_000_000.0).round() as i64
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::probe::{AudioInfo, ColorInfo, InputInfo, VideoInfo};
    use crate::rotate::Rotation;
    use ffmpeg::{codec, color, format::Pixel};

    fn info(name: &str, duration: f64) -> InputInfo {
        InputInfo {
            path: PathBuf::from(name),
            video: VideoInfo {
                codec_id: codec::Id::H264,
                coded_width: 1920,
                coded_height: 1080,
                display_width: 1920,
                display_height: 1080,
                pixel_format: Pixel::YUV420P,
                color: ColorInfo {
                    space: color::Space::BT2020NCL,
                    range: color::Range::MPEG,
                    primaries: color::Primaries::BT2020,
                    transfer: color::TransferCharacteristic::ARIB_STD_B67,
                },
                rotation: Rotation::None,
                fps: Rational::new(30, 1),
                time_base: Rational::new(1, 30),
            },
            audio: None::<AudioInfo>,
            duration,
            stream_count: 1,
        }
    }

    #[test]
    fn formats_day_titles() {
        assert_eq!(
            parse_day(Path::new("2025-06-12_19-50-09.mp4"))
                .unwrap()
                .1,
            "Jun 12th"
        );
        assert_eq!(
            parse_day(Path::new("clip-2025-03-15.mov"))
                .unwrap()
                .1,
            "Mar 15th"
        );
        assert_eq!(title(Day { year: 2025, month: 1, day: 1 }), "Jan 1st");
        assert_eq!(title(Day { year: 2025, month: 2, day: 2 }), "Feb 2nd");
        assert_eq!(title(Day { year: 2025, month: 3, day: 3 }), "Mar 3rd");
        assert_eq!(title(Day { year: 2025, month: 4, day: 4 }), "Apr 4th");
        assert_eq!(title(Day { year: 2025, month: 5, day: 11 }), "May 11th");
        assert_eq!(title(Day { year: 2025, month: 5, day: 12 }), "May 12th");
        assert_eq!(title(Day { year: 2025, month: 5, day: 13 }), "May 13th");
        assert_eq!(title(Day { year: 2025, month: 5, day: 21 }), "May 21st");
    }

    #[test]
    fn rejects_names_without_a_date() {
        assert!(parse_day(Path::new("vacation.mp4")).is_err());
        assert!(parse_day(Path::new("2025-13-01.mp4")).is_err());
        assert!(parse_day(Path::new("2025-02-30.mp4")).is_err());
    }

    #[test]
    fn groups_clips_from_the_same_day() {
        let infos = [
            info("2025-06-12_10-00-00.mp4", 10.0),
            info("2025-06-12_11-00-00.mp4", 20.0),
            info("2025-03-15_09-00-00.mp4", 5.0),
        ];
        assert_eq!(
            build(&infos).unwrap(),
            vec![
                DayChapter {
                    title: "Jun 12th".into(),
                    start: 0,
                    end: 30_000_000,
                },
                DayChapter {
                    title: "Mar 15th".into(),
                    start: 30_000_000,
                    end: 35_000_000,
                },
            ]
        );
    }
}
