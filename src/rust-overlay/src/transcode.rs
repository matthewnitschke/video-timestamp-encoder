//! Decode -> overlay -> encode/mux pipeline built directly on libav*.
//!
//! Non-video streams are copied at the packet level, so audio and subtitles are
//! never re-encoded.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use ffmpeg::codec::context::Context as CodecContext;
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling;
use ffmpeg::{codec, encoder, format, frame, media, picture, Dictionary, Packet, Rational};

use crate::cli::{Color, EncoderChoice, Options};
use crate::mask::{self, Mask};
use crate::overlay::{self, ChromaMask, Range};
use crate::rotate::Rotation;

const MASK_CHROMA_LOG2: u32 = 1;

pub struct Report {
    pub frames: u64,
    pub elapsed: Duration,
    pub decode: Duration,
    pub overlay: Duration,
    pub send: Duration,
    pub receive: Duration,
    pub write: Duration,
    pub width: u32,
    pub height: u32,
    pub encoder: &'static str,
    pub font_size: f64,
    pub rotation: Rotation,
    pub output_bytes: u64,
}

pub fn run(opts: &Options, date_text: &str) -> Result<Report> {
    let started = Instant::now();

    if !opts.in_place && opts.output.exists() && !opts.overwrite {
        bail!(
            "{} already exists (pass --overwrite to replace it)",
            opts.output.display()
        );
    }

    // ---------------------------------------------------------------- input
    let mut ictx = format::input(&opts.input)
        .with_context(|| format!("opening input {}", opts.input.display()))?;

    let (video_index, mut decoder, coded_width, coded_height, width, height, fps, range, rotation) = {
        let stream = ictx
            .streams()
            .best(media::Type::Video)
            .ok_or_else(|| anyhow!("{} has no video stream", opts.input.display()))?;

        let mut decoder_ctx = CodecContext::from_parameters(stream.parameters())
            .context("creating decoder")?;
        // ffmpeg's command line decodes with frame threading by default; the
        // library default is a single thread, which is ~5x slower here.
        decoder_ctx.set_threading(codec::threading::Config {
            kind: codec::threading::Type::Frame,
            count: opts.threads,
            ..Default::default()
        });
        let decoder = decoder_ctx
            .decoder()
            .video()
            .context("opening video decoder")?;

        let fps = pick_frame_rate(stream.avg_frame_rate(), stream.rate());
        let range = match decoder.color_range() {
            ffmpeg::color::Range::JPEG => Range::Pc,
            _ => Range::Tv,
        };
        // Rotation metadata tells players to turn the coded frame upright.
        // Burn the date into the upright orientation, like ffmpeg's autorotate.
        let rotation = Rotation::from_stream(&stream);
        let coded_width = decoder.width();
        let coded_height = decoder.height();
        let (width, height) = if rotation.swapped() {
            (coded_height, coded_width)
        } else {
            (coded_width, coded_height)
        };

        (
            stream.index(),
            decoder,
            coded_width,
            coded_height,
            width,
            height,
            fps,
            range,
            rotation,
        )
    };

    if coded_width == 0 || coded_height == 0 {
        bail!("could not determine video dimensions");
    }
    if width % 2 != 0 || height % 2 != 0 {
        bail!(
            "unsupported {coded_width}x{coded_height} video: yuv420p output needs even dimensions"
        );
    }

    let time_base = Rational::new(fps.denominator(), fps.numerator());

    // --------------------------------------------------------------- encoder
    let encoder_name = choose_encoder(&opts.encoder)?;
    let is_software = encoder_name.starts_with("lib");

    // ---------------------------------------------------------------- output
    let temp = temp_path(&opts.output)?;
    let mut octx = format::output(&temp)
        .with_context(|| format!("creating output {}", temp.display()))?;

    let codec = encoder::find_by_name(encoder_name)
        .ok_or_else(|| anyhow!("encoder {encoder_name} is not available"))?;

    let video_encoder = build_encoder(
        codec,
        encoder_name,
        width,
        height,
        fps,
        time_base,
        is_software,
        &decoder,
        opts,
    )?;

    let video_out_index;
    {
        let mut stream = octx.add_stream(codec).context("adding video stream")?;
        stream.set_time_base(time_base);
        stream.set_rate(fps);
        stream.set_avg_frame_rate(fps);
        stream.set_parameters(&video_encoder);
        video_out_index = stream.index();
    }

    // ------------------------------------------------------- stream copy map
    let mut copies: Vec<CopyStream> = Vec::new();
    {
        for stream in ictx.streams() {
            if stream.index() == video_index {
                continue;
            }
            let mut tmp = CodecContext::new();
            tmp.set_parameters(stream.parameters())
                .context("copying stream parameters")?;
            let mut out = octx
                .add_stream_with(&tmp)
                .with_context(|| format!("adding stream {}", stream.index()))?;
            out.set_time_base(stream.time_base());
            unsafe {
                let ptr = out.as_mut_ptr();
                if !ptr.is_null() && !(*ptr).codecpar.is_null() {
                    // Let the muxer re-tag copied streams.
                    (*(*ptr).codecpar).codec_tag = 0;
                }
            }
            copies.push(CopyStream {
                in_index: stream.index(),
                out_index: out.index(),
                in_time_base: stream.time_base(),
            });
        }
    }

    // -------------------------------------------------------------- metadata
    if opts.copy_metadata {
        let mut metadata = Dictionary::new();
        for (key, value) in ictx.metadata().iter() {
            metadata.set(key, value);
        }
        metadata.set("burned", "1");
        octx.set_metadata(metadata);
    }

    let mut header_options = Dictionary::new();
    if opts.copy_metadata && is_mp4_family(&opts.output) {
        header_options.set("movflags", "+use_metadata_tags");
    }
    octx.write_header_with(header_options)
        .context("writing output header")?;

    // ----------------------------------------------------------- overlay mask
    let font_bytes = match &opts.font {
        Some(path) => fs::read(path)
            .with_context(|| format!("reading font {}", path.display()))?,
        None => DEFAULT_FONT.to_vec(),
    };
    let font = mask::load_font(&font_bytes)?;

    let font_size = ((width as f64 * width as f64 + height as f64 * height as f64).sqrt()
        / opts.font_size_divisor)
        .round();
    let text_mask = mask::render(&font, date_text, font_size as f32);
    if text_mask.is_empty() {
        bail!("rendered overlay mask is empty");
    }

    let dest_x = (width as f64 / opts.margin_divisor) as usize;
    let dest_y = (height as f64 / opts.margin_divisor) as usize;

    let chroma = mask::chroma_mask(
        &text_mask,
        dest_x,
        dest_y,
        MASK_CHROMA_LOG2,
        MASK_CHROMA_LOG2,
    );
    let cfg = OverlayConfig {
        mask: text_mask,
        chroma: ChromaMask {
            x: chroma.0,
            y: chroma.1,
            width: chroma.2,
            height: chroma.3,
            data: chroma.4,
        },
        dest_x,
        dest_y,
        range,
        white: opts.color == Color::White,
    };

    // ------------------------------------------------------------ frame loop
    let mut state = EncodeState {
        encoder: video_encoder,
        scaler: None,
        converted: frame::Video::empty(),
        next_pts: 0,
        out_index: video_out_index,
        time_base,
        rotation,
    };
    let mut timings = Timings::default();
    let mut decoded = frame::Video::empty();
    let total_frames = estimate_frames(&ictx, fps);
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stderr());

    let result = (|| -> Result<()> {
        for (stream, packet) in ictx.packets() {
            let index = stream.index();
            if index == video_index {
                let now = Instant::now();
                let _ = decoder.send_packet(&packet);
                timings.decode += now.elapsed();
                loop {
                    let result = decoder.receive_frame(&mut decoded);
                    if result.is_err() {
                        break;
                    }
                    process_frame(
                        &mut decoded,
                        &cfg,
                        &mut state,
                        &mut octx,
                        &mut timings,
                    )?;
                }
            } else if let Some(copy) = copies.iter().find(|c| c.in_index == index) {
                let mut packet = packet;
                packet.set_stream(copy.out_index);
                // The muxer may rewrite stream time bases in write_header, so
                // read the current one instead of the pre-header value.
                let out_time_base = octx
                    .stream(copy.out_index)
                    .map(|stream| stream.time_base())
                    .unwrap_or(copy.in_time_base);
                packet.rescale_ts(copy.in_time_base, out_time_base);
                packet
                    .write_interleaved(&mut octx)
                    .context("writing copied packet")?;
            }

            if !opts.quiet && interactive && state.next_pts % 60 == 0 {
                print_progress(state.next_pts, total_frames, started.elapsed());
            }
        }

        // Flush the decoder, then the encoder.
        if decoder.send_eof().is_ok() {
            while decoder.receive_frame(&mut decoded).is_ok() {
                process_frame(&mut decoded, &cfg, &mut state, &mut octx, &mut timings)?;
            }
        }
        state.encoder.send_eof().ok();
        drain_encoder(
            &mut state.encoder,
            &mut octx,
            state.out_index,
            state.time_base,
            &mut timings,
        )?;
        octx.write_trailer().context("writing output trailer")?;
        Ok(())
    })();

    // Always drop the muxer (and close the file) before renaming or cleaning up.
    drop(octx);

    if let Err(error) = result {
        if !opts.in_place {
            let _ = fs::remove_file(&temp);
        }
        return Err(error);
    }

    if opts.in_place {
        fs::rename(&temp, &opts.output)
            .with_context(|| format!("replacing {}", opts.output.display()))?;
    } else {
        fs::rename(&temp, &opts.output)
            .with_context(|| format!("moving output to {}", opts.output.display()))?;
    }

    let elapsed = started.elapsed();
    let output_bytes = fs::metadata(&opts.output).map(|m| m.len()).unwrap_or(0);

    Ok(Report {
        frames: state.next_pts as u64,
        elapsed,
        decode: timings.decode,
        overlay: timings.overlay,
        send: timings.send,
        receive: timings.receive,
        write: timings.write,
        width,
        height,
        encoder: encoder_name,
        font_size,
        rotation,
        output_bytes,
    })
}

// ---------------------------------------------------------------------- state

struct CopyStream {
    in_index: usize,
    out_index: usize,
    in_time_base: Rational,
}

struct EncodeState {
    encoder: ffmpeg::codec::encoder::video::Encoder,
    scaler: Option<scaling::Context>,
    converted: frame::Video,
    next_pts: i64,
    out_index: usize,
    time_base: Rational,
    rotation: Rotation,
}

struct OverlayConfig {
    mask: Mask,
    chroma: ChromaMask,
    dest_x: usize,
    dest_y: usize,
    range: Range,
    white: bool,
}

#[derive(Default)]
struct Timings {
    decode: Duration,
    overlay: Duration,
    send: Duration,
    receive: Duration,
    write: Duration,
}


fn process_frame(
    decoded: &mut frame::Video,
    cfg: &OverlayConfig,
    state: &mut EncodeState,
    octx: &mut format::context::Output,
    timings: &mut Timings,
) -> Result<()> {
    let pts = state.next_pts;
    state.next_pts += 1;

    // Normalize to 8-bit 4:2:0. `yuvj420p` has the same memory layout as
    // `yuv420p`; only the range tag differs, which the encoder carries.
    let source_format = decoded.format();
    let normalized: &mut frame::Video = match source_format {
        Pixel::YUV420P => decoded,
        Pixel::YUVJ420P => {
            decoded.set_format(Pixel::YUV420P);
            decoded
        }
        _ => {
            if state.scaler.is_none() {
                state.scaler = Some(
                    scaling::Context::get(
                        source_format,
                        decoded.width(),
                        decoded.height(),
                        Pixel::YUV420P,
                        decoded.width(),
                        decoded.height(),
                        scaling::Flags::FAST_BILINEAR,
                    )
                    .context("creating scaler")?,
                );
            }
            state
                .scaler
                .as_mut()
                .unwrap()
                .run(decoded, &mut state.converted)
                .context("converting frame to yuv420p")?;
            &mut state.converted
        }
    };

    let mut upright = state.rotation.apply(normalized)?;
    let work: &mut frame::Video = upright.as_mut().unwrap_or(normalized);

    work.set_pts(Some(pts));
    work.set_kind(picture::Type::None);

    let now = Instant::now();
    overlay::apply(
        work,
        &cfg.mask,
        &cfg.chroma,
        cfg.dest_x,
        cfg.dest_y,
        cfg.range,
        cfg.white,
    );
    timings.overlay += now.elapsed();

    let now = Instant::now();
    state
        .encoder
        .send_frame(work)
        .context("submitting frame to encoder")?;
    timings.send += now.elapsed();

    drain_encoder(
        &mut state.encoder,
        octx,
        state.out_index,
        state.time_base,
        timings,
    )
}

fn drain_encoder(
    encoder: &mut ffmpeg::codec::encoder::video::Encoder,
    octx: &mut format::context::Output,
    out_index: usize,
    encoder_time_base: Rational,
    timings: &mut Timings,
) -> Result<()> {
    // write_header can change the stream time base (mp4 uses its own timescale),
    // so packets produced in the encoder time base must be rescaled here.
    let output_time_base = octx
        .stream(out_index)
        .map(|stream| stream.time_base())
        .unwrap_or(encoder_time_base);

    let mut packet = Packet::empty();
    loop {
        let now = Instant::now();
        let result = encoder.receive_packet(&mut packet);
        timings.receive += now.elapsed();
        match result {
            Ok(()) => {
                packet.set_stream(out_index);
                packet.rescale_ts(encoder_time_base, output_time_base);
                let now = Instant::now();
                packet
                    .write_interleaved(octx)
                    .context("writing encoded packet")?;
                timings.write += now.elapsed();
            }
            Err(error) if error == ffmpeg::Error::Eof || is_again(error) => break,
            Err(error) => return Err(anyhow!("encoder failed: {error}")),
        }
    }
    Ok(())
}

fn is_again(error: ffmpeg::Error) -> bool {
    error
        == ffmpeg::Error::Other {
            errno: ffmpeg::error::EAGAIN,
        }
}

// -------------------------------------------------------------------- encoder

fn choose_encoder(choice: &EncoderChoice) -> Result<&'static str> {
    let available = |name: &str| encoder::find_by_name(name).is_some();

    let candidates: Vec<&'static str> = match choice {
        // Software x264 with a fast preset beats VideoToolbox on Apple
        // silicon and is a safe fallback everywhere. Hardware encoders stay
        // first in line only when no libx264 is available.
        EncoderChoice::Auto => {
            let mut names = vec!["libx264"];
            #[cfg(target_os = "macos")]
            names.push("h264_videotoolbox");
            #[cfg(target_os = "linux")]
            {
                names.push("h264_nvenc");
                names.push("h264_qsv");
            }
            #[cfg(target_os = "windows")]
            {
                names.push("h264_nvenc");
                names.push("h264_qsv");
            }
            names
        }
        EncoderChoice::VideoToolbox => vec!["h264_videotoolbox"],
        EncoderChoice::Nvenc => vec!["h264_nvenc"],
        EncoderChoice::Qsv => vec!["h264_qsv"],
        EncoderChoice::Libx264 => vec!["libx264"],
        EncoderChoice::Named(name) => {
            let leaked: &'static str = Box::leak(name.clone().into_boxed_str());
            vec![leaked]
        }
    };

    for name in candidates {
        if available(name) {
            return Ok(name);
        }
    }

    bail!(
        "no usable encoder found for {:?} (tried {:?})",
        choice,
        match choice {
            EncoderChoice::Auto => "auto",
            _ => "requested",
        }
    )
}

#[allow(clippy::too_many_arguments)]
fn build_encoder(
    codec: ffmpeg::Codec,
    name: &str,
    width: u32,
    height: u32,
    fps: Rational,
    time_base: Rational,
    software: bool,
    decoder: &ffmpeg::codec::decoder::Video,
    opts: &Options,
) -> Result<ffmpeg::codec::encoder::video::Encoder> {
    let mut video = CodecContext::new_with_codec(codec).encoder().video()?;
    video.set_width(width);
    video.set_height(height);
    video.set_format(Pixel::YUV420P);
    video.set_time_base(time_base);
    video.set_frame_rate(Some(fps));
    video.set_max_b_frames(0);
    video.set_gop(gop_size(fps));

    let aspect = decoder.aspect_ratio();
    if aspect.numerator() > 0 && aspect.denominator() > 0 {
        video.set_aspect_ratio(aspect);
    }

    video.set_colorspace(decoder.color_space());
    let color_range = match decoder.color_range() {
        ffmpeg::color::Range::JPEG => ffmpeg::color::Range::JPEG,
        _ => ffmpeg::color::Range::MPEG,
    };
    video.set_color_range(color_range);
    video.set_color_primaries(decoder.color_primaries());
    video.set_color_transfer_characteristic(decoder.color_transfer_characteristic());

    let mut options = Dictionary::new();

    if software {
        options.set("preset", &opts.preset);
        options.set("crf", &format!("{}", opts.crf));
        if opts.encoder_threads > 0 {
            options.set("threads", &opts.encoder_threads.to_string());
        }
    } else {
        let bitrate = opts
            .bitrate
            .unwrap_or_else(|| auto_bitrate(width, height, fps, opts.bpp));
        video.set_bit_rate(bitrate as usize);
    }

    video
        .open_as_with(codec, options)
        .with_context(|| format!("opening encoder {name}"))
}

fn gop_size(fps: Rational) -> u32 {
    let fps = fps.numerator() as f64 / fps.denominator() as f64;
    (fps * 2.0).round().clamp(1.0, 600.0) as u32
}

fn auto_bitrate(width: u32, height: u32, fps: Rational, bpp: f64) -> u64 {
    let fps = fps.numerator() as f64 / fps.denominator() as f64;
    let bits = width as f64 * height as f64 * fps * bpp;
    (bits as u64).clamp(500_000, 200_000_000)
}

fn pick_frame_rate(avg: Rational, rate: Rational) -> Rational {
    for candidate in [avg, rate] {
        let (numerator, denominator) = (candidate.numerator(), candidate.denominator());
        if numerator > 0 && denominator > 0 {
            let fps = numerator as f64 / denominator as f64;
            if (1.0..=240.0).contains(&fps) {
                return candidate;
            }
        }
    }
    Rational::new(30, 1)
}

fn estimate_frames(ictx: &format::context::Input, fps: Rational) -> Option<u64> {
    let duration = ictx.duration();
    if duration <= 0 {
        return None;
    }
    let seconds = duration as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE);
    let fps = fps.numerator() as f64 / fps.denominator() as f64;
    Some((seconds * fps).round() as u64)
}

fn print_progress(frames: i64, total: Option<u64>, elapsed: Duration) {
    let rate = frames as f64 / elapsed.as_secs_f64().max(1e-9);
    match total {
        Some(total) if total > 0 => {
            let percent = (frames as f64 / total as f64 * 100.0).min(100.0);
            eprint!("\r  {frames}/{total} frames ({percent:.0}%)  {rate:.1} fps   ");
        }
        _ => eprint!("\r  {frames} frames  {rate:.1} fps   "),
    }
    use std::io::Write;
    let _ = std::io::stderr().flush();
}

// --------------------------------------------------------------------- paths

fn is_mp4_family(path: &Path) -> bool {
    matches!(
        path.extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "m4v" | "mov" | "3gp")
    )
}

fn temp_path(output: &Path) -> Result<PathBuf> {
    let extension = output
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .ok_or_else(|| {
            anyhow!(
                "output {} needs a file extension so the muxer can be inferred",
                output.display()
            )
        })?;
    let stem = output
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    Ok(output.with_file_name(format!(".{stem}.{}.partial.{extension}", std::process::id())))
}

/// Embedded so the binary stays self contained; override with `--font`.
const DEFAULT_FONT: &[u8] = include_bytes!("../fonts/B612Mono-Regular.ttf");
