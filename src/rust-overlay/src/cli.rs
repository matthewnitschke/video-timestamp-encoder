//! Command line parsing. Kept dependency free so a cold build stays quick.

use std::path::PathBuf;

pub const USAGE: &str = "\
video-date-overlay - burn a MM/DD/YYYY date into the top-left of a video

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

OVERLAY:
        --font <PATH>           TTF/OTF font to use (default: embedded B612 Mono)
        --font-size-divisor <F> Text size is sqrt(w^2+h^2)/F  [default: 42]
        --margin-divisor <F>    Margin is w/F horizontally, h/F vertically
                                [default: 48]
        --color <white|black>   Overlay color [default: white]

ENCODING:
    -e, --encoder <NAME>        auto, videotoolbox, nvenc, qsv, libx264, or any
                                ffmpeg encoder name [default: auto = libx264,
                                with a hardware encoder as fallback]
        --crf <F>               Quality for software encoders [default: 18]
        --preset <NAME>         x264 preset [default: veryfast]
        --bitrate <RATE>        Bitrate for hardware encoders, e.g. 12M, 8000k.
                                Default: derived from resolution and frame rate
        --bpp <F>               Bits per pixel used for the derived bitrate
                                [default: 0.20]
        --threads <N>           Decoder threads, 0 = let ffmpeg decide
                                [default: 0]
        --encoder-threads <N>   x264 encoder threads, 0 = let x264 decide
                                [default: 0]

NORMALIZING:
        --width <PX>            Scale and letterbox into this canvas width
        --height <PX>           Canvas height (default: from the source aspect,
                                or the upright source size)
    -r, --fps <RATE>            Re-time the output to this frame rate, e.g.
                                30 or 30000/1001 [default: from the input]
        --audio-rate <HZ>       Re-encode audio as AAC stereo at this rate and
                                fill missing audio with silence
                                [default: copy the input audio streams]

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
    VideoToolbox,
    Nvenc,
    Qsv,
    Libx264,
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
    pub bitrate: Option<u64>,
    pub bpp: f64,
    pub threads: usize,
    pub encoder_threads: usize,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<(u32, u32)>,
    pub audio_rate: Option<u32>,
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
    let mut preset = "veryfast".to_string();
    let mut bitrate = None;
    let mut bpp = 0.20;
    let mut threads = 0usize;
    let mut encoder_threads = 0usize;
    let mut width = None;
    let mut height = None;
    let mut fps = None;
    let mut audio_rate = None;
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
                font_size_divisor = parse_f64("--font-size-divisor", take_value("--font-size-divisor", inline)?)?
            }
            "--margin-divisor" => {
                margin_divisor = parse_f64("--margin-divisor", take_value("--margin-divisor", inline)?)?
            }
            "--color" => {
                color = match take_value("--color", inline)?.as_str() {
                    "white" => Color::White,
                    "black" => Color::Black,
                    other => return Err(format!("invalid --color {other:?}, expected white or black")),
                }
            }
            "-e" | "--encoder" => {
                encoder = match take_value("--encoder", inline)?.as_str() {
                    "auto" => EncoderChoice::Auto,
                    "videotoolbox" | "vt" | "h264_videotoolbox" => EncoderChoice::VideoToolbox,
                    "nvenc" | "h264_nvenc" => EncoderChoice::Nvenc,
                    "qsv" | "h264_qsv" => EncoderChoice::Qsv,
                    "libx264" | "x264" => EncoderChoice::Libx264,
                    other => EncoderChoice::Named(other.to_string()),
                }
            }
            "--crf" => crf = parse_f64("--crf", take_value("--crf", inline)?)?,
            "--preset" => preset = take_value("--preset", inline)?,
            "--bitrate" => bitrate = Some(parse_rate(&take_value("--bitrate", inline)?)?),
            "--bpp" => bpp = parse_f64("--bpp", take_value("--bpp", inline)?)?,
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
            "--width" => width = Some(parse_dimension("--width", take_value("--width", inline)?)?),
            "--height" => {
                height = Some(parse_dimension(
                    "--height",
                    take_value("--height", inline)?,
                )?)
            }
            "-r" | "--fps" => fps = Some(parse_fps(&take_value("--fps", inline)?)?),
            "--audio-rate" => {
                let rate: u32 = take_value("--audio-rate", inline)?
                    .parse()
                    .map_err(|_| "--audio-rate: expected a number".to_string())?;
                if !(8_000..=192_000).contains(&rate) {
                    return Err("--audio-rate must be between 8000 and 192000".into());
                }
                audio_rate = Some(rate);
            }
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
    if bpp <= 0.0 {
        return Err("--bpp must be positive".into());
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
        bitrate,
        bpp,
        threads,
        encoder_threads,
        width,
        height,
        fps,
        audio_rate,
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

fn parse_dimension(name: &str, value: String) -> Result<u32, String> {
    let number: u32 = value
        .parse()
        .map_err(|_| format!("{name}: invalid number {value:?}"))?;
    if number < 2 || number % 2 != 0 {
        return Err(format!("{name}: must be even and at least 2"));
    }
    Ok(number)
}

/// Parse `30`, `29.97` or `30000/1001` into an exact rational frame rate.
fn parse_fps(value: &str) -> Result<(u32, u32), String> {
    let value = value.trim();
    let (numerator, denominator) = match value.split_once('/') {
        Some((n, d)) => {
            let n: u64 = n
                .trim()
                .parse()
                .map_err(|_| format!("invalid fps {value:?}"))?;
            let d: u64 = d
                .trim()
                .parse()
                .map_err(|_| format!("invalid fps {value:?}"))?;
            (n, d)
        }
        None => {
            let rate: f64 = value
                .parse()
                .map_err(|_| format!("invalid fps {value:?}"))?;
            if !rate.is_finite() || rate <= 0.0 {
                return Err(format!("invalid fps {value:?}"));
            }
            // Keep common rates exact, approximate everything else to 1/1000.
            let common = [
                (23.976, 24000, 1001),
                (29.97, 30000, 1001),
                (59.94, 60000, 1001),
            ];
            if let Some((_, n, d)) = common
                .iter()
                .find(|(approx, _, _)| (*approx - rate).abs() < 0.001)
            {
                (*n, *d)
            } else {
                ((rate * 1000.0).round() as u64, 1000)
            }
        }
    };
    if numerator == 0
        || denominator == 0
        || numerator > u32::MAX as u64
        || denominator > u32::MAX as u64
    {
        return Err(format!("invalid fps {value:?}"));
    }
    let gcd = |mut a: u64, mut b: u64| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let divisor = gcd(numerator, denominator);
    Ok(((numerator / divisor) as u32, (denominator / divisor) as u32))
}

/// Parse `12M`, `8000k`, `1.5m` or a plain bit count.
pub fn parse_rate(value: &str) -> Result<u64, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("empty bitrate".into());
    }
    let (digits, multiplier) = match value.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1_000u64),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1_000_000u64),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1_000_000_000u64),
        _ => (value, 1u64),
    };

    let number: f64 = digits
        .parse()
        .map_err(|_| format!("invalid bitrate {value:?}"))?;
    if !number.is_finite() || number <= 0.0 {
        return Err(format!("invalid bitrate {value:?}"));
    }
    Ok((number * multiplier as f64) as u64)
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
    fn parses_rates() {
        assert_eq!(parse_rate("12M").unwrap(), 12_000_000);
        assert_eq!(parse_rate("8000k").unwrap(), 8_000_000);
        assert_eq!(parse_rate("1500000").unwrap(), 1_500_000);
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
    fn parses_normalization_options() {
        let options = options(&[
            "app",
            "--width=1920",
            "--height",
            "1080",
            "--fps",
            "29.97",
            "--audio-rate=48000",
            "in.mp4",
        ]);
        assert_eq!(options.width, Some(1920));
        assert_eq!(options.height, Some(1080));
        assert_eq!(options.fps, Some((30000, 1001)));
        assert_eq!(options.audio_rate, Some(48_000));
    }

    #[test]
    fn rejects_odd_canvas_and_bad_audio_rate() {
        let parse_error = |args: &[&str]| parse(args.iter().map(|s| s.to_string())).err();
        assert!(parse_error(&["app", "--width", "1919", "in.mp4"]).is_some());
        assert!(parse_error(&["app", "--audio-rate", "100", "in.mp4"]).is_some());
    }
}
