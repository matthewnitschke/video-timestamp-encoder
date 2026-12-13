//! Dependency-free command line parsing, mirroring the overlay tool's style.

use std::path::{Path, PathBuf};

pub const USAGE: &str = "\
video-concat - concatenate MP4 clips into one editor-style sequence

USAGE:
    video-concat [OPTIONS] <INPUT>...

    Every positional argument is an input clip. Use -o/--output for the
    destination (a default name is derived from the first input).

CANVAS:
    Mixed portrait/landscape inputs are fitted to one canvas, centred with
    black bars, like an iMovie project: the largest clip sets the resolution
    and orientation (landscape wins ties). Nothing is cropped.
        --width <PX>            Override canvas width (height from project aspect)
        --height <PX>           Override canvas height (width from project aspect)
    -r, --fps <RATE>            Output frame rate, e.g. 30 or 30000/1001
                                [default: from the first clip]
        --no-audio              Drop audio instead of concatenating it
        --no-remux              Force a full re-encode even if clips match

CHAPTERS:
        --chapters              Add one marker per day, titled Jun 12th.
                                The day is read from YYYY-MM-DD in each input
                                filename; consecutive clips from one day share
                                a single marker.

ENCODING:
    -e, --encoder <NAME>        auto, videotoolbox, nvenc, qsv, libx264, or any
                                 ffmpeg encoder name [default: auto = libx264,
                                 with a hardware encoder as fallback]
        --crf <F>               Quality for software encoders [default: 16]
        --preset <NAME>         x264 preset [default: veryfast]
        --bitrate <RATE>        Bitrate for hardware encoders, e.g. 12M, 8000k.
                                Default: derived from resolution and frame rate
        --bpp <F>               Bits per pixel used for the derived bitrate
                                [default: 0.20]
        --threads <N>           Decoder threads, 0 = let ffmpeg decide
                                [default: 0]

OUTPUT:
    -o, --output <PATH>         Destination path
                                [default: <first stem>.concatenated.mp4]
        --metadata <K=V>        Set a container metadata tag (repeatable)
    -y, --overwrite             Overwrite an existing output file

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

#[derive(Clone, Debug)]
pub struct Options {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<(u32, u32)>,
    pub audio: bool,
    pub no_remux: bool,
    pub chapters: bool,
    pub encoder: EncoderChoice,
    pub crf: f64,
    pub preset: String,
    pub bitrate: Option<u64>,
    pub bpp: f64,
    pub threads: usize,
    pub metadata: Vec<(String, String)>,
    pub overwrite: bool,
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

    let mut inputs = Vec::new();
    let mut output = None;
    let mut width = None;
    let mut height = None;
    let mut fps = None;
    let mut audio = true;
    let mut no_remux = false;
    let mut chapters = false;
    let mut encoder = EncoderChoice::Auto;
    let mut crf = 16.0;
    let mut preset = "veryfast".to_string();
    let mut bitrate = None;
    let mut bpp = 0.20;
    let mut threads = 0usize;
    let mut metadata = Vec::new();
    let mut overwrite = false;
    let mut quiet = false;
    let mut benchmark = false;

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
            "-o" | "--output" => output = Some(PathBuf::from(take_value("--output", inline)?)),
            "--width" => width = Some(parse_dimension("--width", take_value("--width", inline)?)?),
            "--height" => {
                height = Some(parse_dimension("--height", take_value("--height", inline)?)?)
            }
            "-r" | "--fps" => fps = Some(parse_rate(&take_value("--fps", inline)?)?),
            "--no-audio" => audio = false,
            "--no-remux" => no_remux = true,
            "--chapters" => chapters = true,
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
            "--bitrate" => bitrate = Some(parse_bitrate(&take_value("--bitrate", inline)?)?),
            "--bpp" => bpp = parse_f64("--bpp", take_value("--bpp", inline)?)?,
            "--threads" => {
                threads = take_value("--threads", inline)?
                    .parse()
                    .map_err(|_| "--threads: expected a number".to_string())?
            }
            "--metadata" => {
                let value = take_value("--metadata", inline)?;
                let (key, value) = value
                    .split_once('=')
                    .ok_or_else(|| "--metadata expects KEY=VALUE".to_string())?;
                if key.is_empty() {
                    return Err("--metadata needs a non-empty key".into());
                }
                metadata.push((key.to_string(), value.to_string()));
            }
            "-y" | "--overwrite" => overwrite = true,
            "-q" | "--quiet" => quiet = true,
            "--benchmark" => benchmark = true,
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option {other}"));
            }
            _ => inputs.push(PathBuf::from(arg)),
        }
    }

    if inputs.is_empty() {
        return Err("missing <INPUT> (pass at least one clip)".into());
    }
    if !(0.0..=51.0).contains(&crf) {
        return Err("--crf must be between 0 and 51".into());
    }
    if bpp <= 0.0 {
        return Err("--bpp must be positive".into());
    }
    if threads > 256 {
        return Err("--threads must be 256 or less".into());
    }
    for value in [width, height].into_iter().flatten() {
        if value < 2 || value % 2 != 0 {
            return Err("canvas dimensions must be even and at least 2".into());
        }
    }

    let output = output.unwrap_or_else(|| default_output(&inputs[0]));
    if inputs.iter().any(|input| input == &output) {
        return Err("refusing to use an input as the output".into());
    }

    Ok(Outcome::Run(Options {
        inputs,
        output,
        width,
        height,
        fps,
        audio,
        no_remux,
        chapters,
        encoder,
        crf,
        preset,
        bitrate,
        bpp,
        threads,
        metadata,
        overwrite,
        quiet,
        benchmark,
    }))
}

fn default_output(input: &Path) -> PathBuf {
    let parent = input.parent().unwrap_or_else(|| Path::new(""));
    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "input".into());
    parent.join(format!("{stem}.concatenated.mp4"))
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
fn parse_rate(value: &str) -> Result<(u32, u32), String> {
    let value = value.trim();
    let (numerator, denominator) = match value.split_once('/') {
        Some((n, d)) => {
            let n: u64 = n.trim().parse().map_err(|_| format!("invalid fps {value:?}"))?;
            let d: u64 = d.trim().parse().map_err(|_| format!("invalid fps {value:?}"))?;
            (n, d)
        }
        None => {
            let rate: f64 = value.parse().map_err(|_| format!("invalid fps {value:?}"))?;
            if !rate.is_finite() || rate <= 0.0 {
                return Err(format!("invalid fps {value:?}"));
            }
            // Keep common rates exact, approximate everything else to 1/1000.
            let common = [(23.976, 24000, 1001), (29.97, 30000, 1001), (59.94, 60000, 1001)];
            if let Some((_, n, d)) = common.iter().find(|(approx, _, _)| (*approx - rate).abs() < 0.001) {
                (*n, *d)
            } else {
                ((rate * 1000.0).round() as u64, 1000)
            }
        }
    };
    if numerator == 0 || denominator == 0 || numerator > u32::MAX as u64 || denominator > u32::MAX as u64 {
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
pub fn parse_bitrate(value: &str) -> Result<u64, String> {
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
    fn all_positionals_are_inputs() {
        let options = options(&["app", "a.mp4", "b.mp4", "-o", "out.mp4"]);
        assert_eq!(options.inputs.len(), 2);
        assert_eq!(options.output, PathBuf::from("out.mp4"));
    }

    #[test]
    fn derives_output_name() {
        let options = options(&["app", "/tmp/2025-01-21.mp4"]);
        assert_eq!(
            options.output,
            PathBuf::from("/tmp/2025-01-21.concatenated.mp4")
        );
    }

    #[test]
    fn parses_rates() {
        assert_eq!(parse_rate("30").unwrap(), (30, 1));
        assert_eq!(parse_rate("30000/1001").unwrap(), (30000, 1001));
        assert_eq!(parse_rate("29.97").unwrap(), (30000, 1001));
    }

    #[test]
    fn parses_bitrates() {
        assert_eq!(parse_bitrate("12M").unwrap(), 12_000_000);
        assert_eq!(parse_bitrate("8000k").unwrap(), 8_000_000);
    }

    #[test]
    fn parses_metadata_tags() {
        let options = options(&[
            "app",
            "--metadata",
            "burned=1",
            "--metadata=overlayed=1",
            "a.mp4",
        ]);
        assert_eq!(
            options.metadata,
            vec![
                ("burned".to_string(), "1".to_string()),
                ("overlayed".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn rejects_metadata_without_value() {
        let args = ["app", "--metadata", "burned", "a.mp4"];
        assert!(parse(args.iter().map(|s| s.to_string())).is_err());
    }

    #[test]
    fn inline_values() {
        let options = options(&["app", "--crf=20", "--width=1920", "a.mp4"]);
        assert_eq!(options.crf, 20.0);
        assert_eq!(options.width, Some(1920));
    }
}
