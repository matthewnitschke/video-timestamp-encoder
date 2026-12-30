//! Command line parsing. Kept dependency free so a cold build stays quick.

use std::path::PathBuf;

pub const USAGE: &str = "\
video-date-overlay - burn a MM/DD/YYYY date into the top-left of a video

Aside from the date overlay and an optional trim window, the video is preserved:
resolution, aspect ratio, frame timing, pixel format, color tags and audio
streams are kept from the input. Trimming and conversion to a different
container (e.g. .mov -> .mp4) happen in the same encode pass.

USAGE:
    video-date-overlay [OPTIONS] <INPUT> [OUTPUT]

ARGS:
    <INPUT>     Source video
    [OUTPUT]    Destination video (default: <input>.overlaid.<ext>, or in place
                with --in-place)

DATE:
    -d, --date <DATE>           Date to burn in (MM/DD/YYYY, YYYY-MM-DD or
                                YYYYMMDD). Defaults to the leading date of the
                                input filename, e.g. 2025-01-21_19-50-09.mp4.

TRIM:
        --start <SECONDS>       Start of the segment to keep, in seconds
                                [default: beginning of input]
        --end <SECONDS>         End of the segment to keep, in seconds
                                [default: end of input]
        --no-overlay            Do not draw the date (useful when trimming a
                                video that already has it burned in). No date
                                argument or filename date is needed

OVERLAY:
        --font <PATH>           TTF/OTF font to use (default: embedded B612 Mono)
        --font-size-divisor <F> Text size is sqrt(w^2+h^2)/F  [default: 42]
        --margin-divisor <F>    Margin is w/F horizontally, h/F vertically
                                [default: 48]
        --color <white|black>   Overlay color [default: white]

ENCODING:
    -e, --encoder <NAME>        auto (preserve source codec family) or any ffmpeg
                                encoder name [default: auto]
        --crf <F>               Quality for software encoders [default: 18]
        --preset <NAME>         x264/x265 preset [default: superfast]
        --threads <N>           Decoder threads, 0 = let ffmpeg decide
                                [default: 0]
        --encoder-threads <N>   Encoder threads, 0 = let ffmpeg decide
                                [default: 0]

OUTPUT:
    -o, --output <PATH>         Destination path (same as the OUTPUT argument)
        --in-place              Replace the input file atomically
    -y, --overwrite             Overwrite an existing output file
        --no-metadata           Do not copy input metadata or tag burned=1

MISC:
    -q, --quiet                 Suppress progress output
        --benchmark             Print per-stage timings
    -h, --help                  Print help
    -V, --version               Print version
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncoderChoice {
    Auto,
    Named(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    White,
    Black,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub input: PathBuf,
    pub output: PathBuf,
    pub date: Option<String>,
    pub font: Option<PathBuf>,
    pub font_size_divisor: f64,
    pub margin_divisor: f64,
    pub color: Color,
    pub encoder: EncoderChoice,
    pub crf: f64,
    pub preset: String,
    pub threads: usize,
    pub encoder_threads: usize,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub no_overlay: bool,
    pub overwrite: bool,
    pub in_place: bool,
    pub copy_metadata: bool,
    pub quiet: bool,
    pub benchmark: bool,
}

pub enum Outcome {
    Run(Options),
    Help,
    Version,
}

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Outcome, String> {
    let mut args = args.into_iter();
    let _program = args.next();

    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut date = None;
    let mut font = None;
    let mut font_size_divisor = 42.0;
    let mut margin_divisor = 48.0;
    let mut color = Color::White;
    let mut encoder = EncoderChoice::Auto;
    let mut crf = 18.0;
    let mut preset = "superfast".to_string();
    let mut threads = 0usize;
    let mut encoder_threads = 0usize;
    let mut start = None;
    let mut end = None;
    let mut no_overlay = false;
    let mut overwrite = false;
    let mut in_place = false;
    let mut copy_metadata = true;
    let mut quiet = false;
    let mut benchmark = false;

    let mut positional: Vec<String> = Vec::new();

    while let Some(arg) = args.next() {
        let mut take_value = |name: &str, inline: Option<String>| -> Result<String, String> {
            inline
                .or_else(|| args.next())
                .ok_or_else(|| format!("{name} requires a value"))
        };

        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with('-') => {
                (flag.to_string(), Some(value.to_string()))
            }
            _ => (arg.clone(), None),
        };

        match flag.as_str() {
            "-h" | "--help" => return Ok(Outcome::Help),
            "-V" | "--version" => return Ok(Outcome::Version),
            "-d" | "--date" => date = Some(take_value("--date", inline)?),
            "-o" | "--output" => output = Some(PathBuf::from(take_value("--output", inline)?)),
            "--font" => font = Some(PathBuf::from(take_value("--font", inline)?)),
            "--font-size-divisor" => {
                font_size_divisor =
                    parse_f64("--font-size-divisor", take_value("--font-size-divisor", inline)?)?
            }
            "--margin-divisor" => {
                margin_divisor =
                    parse_f64("--margin-divisor", take_value("--margin-divisor", inline)?)?
            }
            "--color" => {
                color = match take_value("--color", inline)?.as_str() {
                    "white" => Color::White,
                    "black" => Color::Black,
                    other => return Err(format!("invalid --color {other:?}, expected white or black")),
                }
            }
            "-e" | "--encoder" => {
                let value = take_value("--encoder", inline)?;
                encoder = if value == "auto" {
                    EncoderChoice::Auto
                } else {
                    EncoderChoice::Named(value)
                };
            }
            "--crf" => crf = parse_f64("--crf", take_value("--crf", inline)?)?,
            "--preset" => preset = take_value("--preset", inline)?,
            "--threads" => {
                threads = take_value("--threads", inline)?
                    .parse()
                    .map_err(|_| "--threads: expected a number".to_string())?
            }
            "--encoder-threads" => {
                encoder_threads = take_value("--encoder-threads", inline)?
                    .parse()
                    .map_err(|_| "--encoder-threads: expected a number".to_string())?
            }
            "--start" => {
                start = Some(parse_f64("--start", take_value("--start", inline)?)?)
            }
            "--end" => end = Some(parse_f64("--end", take_value("--end", inline)?)?),
            "--no-overlay" => no_overlay = true,
            "-y" | "--overwrite" => overwrite = true,
            "--in-place" => in_place = true,
            "--no-metadata" => copy_metadata = false,
            "-q" | "--quiet" => quiet = true,
            "--benchmark" => benchmark = true,
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option {other}"))
            }
            _ => positional.push(arg),
        }
    }

    if positional.len() > 2 {
        return Err("too many positional arguments".into());
    }
    if let Some(first) = positional.first() {
        input = Some(PathBuf::from(first));
    }
    if let Some(second) = positional.get(1) {
        if output.is_some() {
            return Err("output given both as an argument and --output".into());
        }
        output = Some(PathBuf::from(second));
    }

    let input = input.ok_or("missing <INPUT>")?;
    if font_size_divisor <= 0.0 {
        return Err("--font-size-divisor must be positive".into());
    }
    if margin_divisor <= 0.0 {
        return Err("--margin-divisor must be positive".into());
    }
    if threads > 256 {
        return Err("--threads must be 256 or less".into());
    }
    if encoder_threads > 256 {
        return Err("--encoder-threads must be 256 or less".into());
    }
    if !(0.0..=51.0).contains(&crf) {
        return Err("--crf must be between 0 and 51".into());
    }
    if let Some(start) = start {
        if !start.is_finite() || start < 0.0 {
            return Err("--start must be a non-negative number of seconds".into());
        }
    }
    if let Some(end) = end {
        if !end.is_finite() || end <= 0.0 {
            return Err("--end must be a positive number of seconds".into());
        }
    }
    if let (Some(start), Some(end)) = (start, end) {
        if end <= start {
            return Err("--end must be greater than --start".into());
        }
    }

    let output = if in_place {
        if output.is_some() && output.as_ref() != Some(&input) {
            return Err("--in-place conflicts with an explicit output path".into());
        }
        input.clone()
    } else {
        output.unwrap_or_else(|| default_output(&input))
    };

    if !in_place && output == input {
        return Err("refusing to overwrite the input; use --in-place".into());
    }

    Ok(Outcome::Run(Options {
        input,
        output,
        date,
        font,
        font_size_divisor,
        margin_divisor,
        color,
        encoder,
        crf,
        preset,
        threads,
        encoder_threads,
        start,
        end,
        no_overlay,
        overwrite,
        in_place,
        copy_metadata,
        quiet,
        benchmark,
    }))
}

fn default_output(input: &std::path::Path) -> PathBuf {
    let parent = input.parent().unwrap_or_else(|| std::path::Path::new(""));
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let ext = input
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mp4".into());
    parent.join(format!("{stem}.overlaid.{ext}"))
}

fn parse_f64(name: &str, value: String) -> Result<f64, String> {
    value
        .parse::<f64>()
        .map_err(|_| format!("{name}: invalid number {value:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Options {
        match parse(args.iter().map(|s| s.to_string())).unwrap() {
            Outcome::Run(options) => options,
            _ => panic!("expected run"),
        }
    }

    #[test]
    fn derives_output_name() {
        let options = options(&["app", "/tmp/2025-01-21_10-00-00.mp4"]);
        assert_eq!(
            options.output,
            PathBuf::from("/tmp/2025-01-21_10-00-00.overlaid.mp4")
        );
    }

    #[test]
    fn positional_output_wins() {
        let options = options(&["app", "in.mp4", "out.mp4"]);
        assert_eq!(options.output, PathBuf::from("out.mp4"));
    }

    #[test]
    fn inline_values() {
        let options = options(&["app", "--date=01/21/2025", "--crf=20", "in.mp4"]);
        assert_eq!(options.date.as_deref(), Some("01/21/2025"));
        assert_eq!(options.crf, 20.0);
    }

    #[test]
    fn parses_thread_counts() {
        let options = options(&["app", "--threads=4", "--encoder-threads=8", "in.mp4"]);
        assert_eq!(options.threads, 4);
        assert_eq!(options.encoder_threads, 8);
    }

    #[test]
    fn rejects_unknown_normalization_options() {
        let parse_error = |args: &[&str]| parse(args.iter().map(|s| s.to_string())).err();
        assert!(parse_error(&["app", "--width", "1920", "in.mp4"]).is_some());
        assert!(parse_error(&["app", "--fps", "30", "in.mp4"]).is_some());
        assert!(parse_error(&["app", "--audio-rate", "48000", "in.mp4"]).is_some());
    }

    #[test]
    fn parses_trim_and_no_overlay() {
        let options = options(&[
            "app",
            "--start",
            "1.5",
            "--end=4.25",
            "--no-overlay",
            "in.mov",
            "out.mp4",
        ]);
        assert_eq!(options.start, Some(1.5));
        assert_eq!(options.end, Some(4.25));
        assert!(options.no_overlay);
        assert!(!options.in_place);
        assert_eq!(options.input, PathBuf::from("in.mov"));
        assert_eq!(options.output, PathBuf::from("out.mp4"));
    }

    #[test]
    fn rejects_invalid_trim_ranges() {
        let parse_error = |args: &[&str]| parse(args.iter().map(|s| s.to_string())).err();
        assert!(parse_error(&["app", "--start", "-1", "in.mov"]).is_some());
        assert!(parse_error(&["app", "--start", "nan", "in.mov"]).is_some());
        assert!(parse_error(&["app", "--end", "0", "in.mov"]).is_some());
        assert!(parse_error(&["app", "--start", "5", "--end", "5", "in.mov"]).is_some());
        assert!(parse_error(&["app", "--start", "6", "--end", "5", "in.mov"]).is_some());
        assert!(parse_error(&["app", "--start", "0", "--end", "5", "in.mov"]).is_none());
    }
}
