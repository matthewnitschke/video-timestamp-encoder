//! Decode -> optional trim -> optional overlay -> encode/mux on libav*.
//!
//! Burning the date and trimming to an optional `[start, end)` window are the
//! only transformations applied: no scaling, canvas/letterbox, frame-rate
//! conform, color/tone mapping, or audio re-encoding. Source resolution, pixel
//! format, color tags, frame timing and non-video streams are preserved, and the
//! encoder family matches the input codec (HEVC -> x265, H.264 -> x264) at a
//! visually lossless CRF.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use ffmpeg::codec::context::Context as CodecContext;
use ffmpeg::codec::Id as CodecId;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::packet::side_data::Type as SideDataType;
use ffmpeg::software::scaling;
use ffmpeg::{
    codec, color, encoder, ffi, format, frame, media, picture, Dictionary, Packet, Rational,
};

use crate::cli::{Color, EncoderChoice, Options};
use crate::mask::{self, Mask};
use crate::overlay::{self, ChromaMask, Layout, Range};
use crate::rotate::Rotation;

pub struct Report {
    pub frames: u64,
    pub elapsed: Duration,
    pub decode: Duration,
    pub overlay: Duration,
    pub scale: Duration,
    pub send: Duration,
    pub receive: Duration,
    pub write: Duration,
    pub width: u32,
    pub height: u32,
    pub encoder: String,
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

    let geometry = inspect(&ictx, opts)?;
    let InputGeometry {
        video_index,
        mut decoder,
        source_fps,
        in_time_base,
        rotation,
        display_matrix,
        sar,
        source_format,
        source_color,
        codec_id,
        width: source_width,
        height: source_height,
    } = geometry;

    if source_width == 0 || source_height == 0 {
        bail!("could not determine video dimensions");
    }
    if source_width % 2 != 0 || source_height % 2 != 0 {
        bail!(
            "unsupported {source_width}x{source_height} video: 4:2:0 output needs even dimensions"
        );
    }

    let (width, height) = (source_width, source_height);
    let aspect = sar;
    let time_base = if in_time_base.numerator() > 0 && in_time_base.denominator() > 0 {
        in_time_base
    } else if source_fps.numerator() > 0 {
        Rational::new(source_fps.denominator(), source_fps.numerator())
    } else {
        Rational::new(1, 30)
    };
    if rotation != Rotation::None && !keeps_rotation(&opts.output) {
        bail!("this video is rotated; use an .mp4, .mov, .m4v or .mkv output so the rotation is kept");
    }

    let trim_start_ts = opts
        .start
        .and_then(|seconds| seconds_to_ticks(seconds, time_base));
    let trim_end_ts = opts
        .end
        .and_then(|seconds| seconds_to_ticks(seconds, time_base));

    // Seek close to (but never past) the start point, then decode and discard
    // pre-start frames for frame-accurate cuts. If seeking fails we still decode
    // from the beginning and drop frames outside the window.
    if let Some(seconds) = opts.start {
        if seconds > 0.0 {
            let target_us = (seconds * 1_000_000.0).round() as i64;
            let _ = ictx.seek(target_us, ..target_us);
            decoder.flush();
        }
    }

    // --------------------------------------------------------------- encoders
    let encoder_candidates = choose_encoder(&opts.encoder, codec_id);
    let (encoder_name, codec, video_encoder, output_format) = open_best_encoder(
        &encoder_candidates,
        width,
        height,
        source_fps,
        time_base,
        aspect,
        source_color,
        source_format,
        opts,
    )?;
    let layout = Layout::from_format(output_format)
        .ok_or_else(|| anyhow!("unsupported output pixel format {output_format:?}"))?;

    // ---------------------------------------------------------------- output
    let temp = temp_path(&opts.output)?;
    let mut octx =
        format::output(&temp).with_context(|| format!("creating output {}", temp.display()))?;

    let video_out_index;
    {
        let mut stream = octx.add_stream(codec).context("adding video stream")?;
        stream.set_time_base(time_base);
        stream.set_parameters(&video_encoder);
        // QuickTime on macOS requires the `hvc1` codec tag for HEVC; the default
        // tag produced by libx265/x265 is `hev1` which QuickTime rejects.
        if codec_id == CodecId::HEVC && is_mp4_family(&opts.output) {
            unsafe {
                let ptr = stream.as_mut_ptr();
                if !ptr.is_null() && !(*ptr).codecpar.is_null() {
                    // MKTAG('h','v','c','1') = 0x31637668
                    (*(*ptr).codecpar).codec_tag = 0x3163_7668;
                }
            }
        }
        if let Some(matrix) = &display_matrix {
            set_display_matrix(&mut stream, matrix)?;
        }
        video_out_index = stream.index();
    }

    // All non-video streams are copied packet-for-packet, with no re-encoding.
    // Streams with no codec (e.g. attachment/metadata streams) are skipped
    // because the muxer cannot tag them.
    let mut copies: Vec<CopyStream> = Vec::new();
    for stream in ictx.streams() {
        if stream.index() == video_index {
            continue;
        }
        if stream.parameters().id() == codec::Id::None {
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
        let stream_tb = stream.time_base();
        copies.push(CopyStream {
            in_index: stream.index(),
            out_index: out.index(),
            in_time_base: stream_tb,
            start_ts: opts
                .start
                .and_then(|seconds| seconds_to_ticks(seconds, stream_tb)),
            end_ts: opts
                .end
                .and_then(|seconds| seconds_to_ticks(seconds, stream_tb)),
        });
    }

    // --------------------------------------------------------------- metadata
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
    let overlay_cfg = if opts.no_overlay {
        None
    } else {
        let range = if source_color.range == color::Range::JPEG {
            Range::Pc
        } else {
            Range::Tv
        };
        let font_bytes = match &opts.font {
            Some(path) => fs::read(path).with_context(|| format!("reading font {}", path.display()))?,
            None => DEFAULT_FONT.to_vec(),
        };
        let font = mask::load_font(&font_bytes)?;

        let font_size =
            (((width as f64).powi(2) + (height as f64).powi(2)).sqrt() / opts.font_size_divisor).round();
        let text_mask = mask::render(&font, date_text, font_size as f32);
        if text_mask.is_empty() {
            bail!("rendered overlay mask is empty");
        }

        // Margins are measured on the displayed (upright) video.
        let (display_width, display_height) = if rotation.swapped() {
            (height, width)
        } else {
            (width, height)
        };
        let (text_mask, dest_x, dest_y) = rotation.to_stored(
            text_mask,
            (display_width as f64 / opts.margin_divisor) as usize,
            (display_height as f64 / opts.margin_divisor) as usize,
            width as usize,
            height as usize,
        )?;
        let ink_x = dest_x + text_mask.left;
        let ink_y = dest_y + text_mask.top;

        let chroma = mask::chroma_mask(
            &text_mask,
            ink_x,
            ink_y,
            layout.log2_chroma_w,
            layout.log2_chroma_h,
        );
        Some(OverlayConfig {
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
            layout,
        })
    };

    let (display_width, display_height) = if rotation.swapped() {
        (height, width)
    } else {
        (width, height)
    };
    let font_size = if opts.no_overlay {
        0.0
    } else {
        (((width as f64).powi(2) + (height as f64).powi(2)).sqrt() / opts.font_size_divisor).round()
    };

    // ------------------------------------------------------------ frame loop
    let mut state = EncodeState {
        encoder: video_encoder,
        format_scaler: None,
        format_key: None,
        converted: frame::Video::empty(),
        last_pts: None,
        fallback_pts: 0,
        pts_offset: trim_start_ts.unwrap_or(0),
        out_index: video_out_index,
        time_base,
        fps: source_fps,
        output_format,
        source_color,
    };
    let mut timings = Timings::default();
    let mut decoded = frame::Video::empty();
    let mut frames: u64 = 0;
    let mut reached_end = false;
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stderr());

    let result = (|| -> Result<()> {
        for (stream, packet) in ictx.packets() {
            if reached_end {
                break;
            }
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
                    let frame_ts = decoded.pts().or_else(|| decoded.timestamp());
                    match trim_decision(frame_ts, trim_start_ts, trim_end_ts) {
                        TrimDecision::BeforeStart => continue,
                        TrimDecision::AfterEnd => {
                            reached_end = true;
                            break;
                        }
                        TrimDecision::Keep => {}
                    }
                    process_frame(&mut decoded, overlay_cfg.as_ref(), &mut state, &mut octx, &mut timings)?;
                    frames += 1;
                }
            } else if let Some(copy) = copies.iter().find(|c| c.in_index == index) {
                let packet_ts = packet.pts().or_else(|| packet.dts());
                if trim_decision(packet_ts, copy.start_ts, copy.end_ts) != TrimDecision::Keep {
                    continue;
                }
                let mut packet = packet;
                if let Some(offset) = copy.start_ts {
                    let pts = packet.pts().map(|p| p - offset);
                    let dts = packet.dts().map(|d| d - offset);
                    packet.set_pts(pts);
                    packet.set_dts(dts);
                }
                packet.set_stream(copy.out_index);
                let out_time_base = octx
                    .stream(copy.out_index)
                    .map(|stream| stream.time_base())
                    .unwrap_or(copy.in_time_base);
                packet.rescale_ts(copy.in_time_base, out_time_base);
                packet
                    .write_interleaved(&mut octx)
                    .context("writing copied packet")?;
            }

            if !opts.quiet && interactive && frames > 0 && frames % 60 == 0 {
                print_progress(frames, started.elapsed());
            }
        }

        if !reached_end && decoder.send_eof().is_ok() {
            while decoder.receive_frame(&mut decoded).is_ok() {
                let frame_ts = decoded.pts().or_else(|| decoded.timestamp());
                match trim_decision(frame_ts, trim_start_ts, trim_end_ts) {
                    TrimDecision::BeforeStart => continue,
                    TrimDecision::AfterEnd => break,
                    TrimDecision::Keep => {}
                }
                process_frame(&mut decoded, overlay_cfg.as_ref(), &mut state, &mut octx, &mut timings)?;
                frames += 1;
            }
        }
        state.encoder.send_eof().ok();
        drain_encoder(
            &mut state.encoder,
            &mut octx,
            state.out_index,
            state.time_base,
            source_fps,
            &mut timings,
        )?;
        octx.write_trailer().context("writing output trailer")?;
        Ok(())
    })();

    drop(octx);

    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }

    fs::rename(&temp, &opts.output)
        .with_context(|| format!("moving output to {}", opts.output.display()))?;

    let elapsed = started.elapsed();
    let output_bytes = fs::metadata(&opts.output).map(|m| m.len()).unwrap_or(0);

    Ok(Report {
        frames,
        elapsed,
        decode: timings.decode,
        overlay: timings.overlay,
        scale: timings.scale,
        send: timings.send,
        receive: timings.receive,
        write: timings.write,
        width: display_width,
        height: display_height,
        encoder: encoder_name.to_string(),
        font_size,
        rotation,
        output_bytes,
    })
}

// ------------------------------------------------------------------ geometry

struct InputGeometry {
    video_index: usize,
    decoder: ffmpeg::codec::decoder::Video,
    source_fps: Rational,
    in_time_base: Rational,
    rotation: Rotation,
    display_matrix: Option<Vec<u8>>,
    sar: Rational,
    source_format: Pixel,
    source_color: ColorInfo,
    codec_id: CodecId,
    width: u32,
    height: u32,
}

fn inspect(ictx: &format::context::Input, opts: &Options) -> Result<InputGeometry> {
    let stream = ictx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("{} has no video stream", opts.input.display()))?;

    let mut decoder_ctx =
        CodecContext::from_parameters(stream.parameters()).context("creating decoder")?;
    decoder_ctx.set_threading(codec::threading::Config {
        kind: codec::threading::Type::Frame,
        count: opts.threads,
        ..Default::default()
    });
    let decoder = decoder_ctx
        .decoder()
        .video()
        .context("opening video decoder")?;

    let rotation = Rotation::from_stream(&stream);
    let display_matrix = stream
        .side_data()
        .find(|data| data.kind() == SideDataType::DisplayMatrix)
        .map(|data| data.data().to_vec());
    let (width, height) = (decoder.width(), decoder.height());
    let sar = normalize_sar(decoder.aspect_ratio());

    // The decoder carries the exact decoded pixel format even before the first
    // frame is decoded, so the encoder can be configured with the source format
    // (including 10-bit HDR) rather than a normalized default.
    let source_format = decoder.format();

    let source_color = ColorInfo {
        space: decoder.color_space(),
        range: decoder.color_range(),
        primaries: decoder.color_primaries(),
        transfer: decoder.color_transfer_characteristic(),
    };

    Ok(InputGeometry {
        video_index: stream.index(),
        decoder,
        source_fps: pick_frame_rate(stream.avg_frame_rate(), stream.rate()),
        in_time_base: stream.time_base(),
        rotation,
        display_matrix,
        sar,
        source_format,
        source_color,
        codec_id: stream.parameters().id(),
        width,
        height,
    })
}

fn normalize_sar(sar: Rational) -> Rational {
    if sar.numerator() > 0 && sar.denominator() > 0 {
        sar
    } else {
        Rational::new(1, 1)
    }
}

/// Source color description, kept exactly as tagged (unspecified stays
/// unspecified) so no color conversion or tone mapping takes place.
#[derive(Clone, Copy, Debug)]
struct ColorInfo {
    space: color::Space,
    range: color::Range,
    primaries: color::Primaries,
    transfer: color::TransferCharacteristic,
}

fn set_frame_color(frame: &mut frame::Video, color: ColorInfo) {
    frame.set_color_space(color.space);
    frame.set_color_range(color.range);
    frame.set_color_primaries(color.primaries);
    frame.set_color_transfer_characteristic(color.transfer);
}

fn frame_color(frame: &frame::Video, probed: ColorInfo) -> ColorInfo {
    ColorInfo {
        space: if frame.color_space() == color::Space::Unspecified {
            probed.space
        } else {
            frame.color_space()
        },
        range: if frame.color_range() == color::Range::Unspecified {
            probed.range
        } else {
            frame.color_range()
        },
        primaries: if frame.color_primaries() == color::Primaries::Unspecified {
            probed.primaries
        } else {
            frame.color_primaries()
        },
        transfer: if frame.color_transfer_characteristic()
            == color::TransferCharacteristic::Unspecified
        {
            probed.transfer
        } else {
            frame.color_transfer_characteristic()
        },
    }
}

/// Configure swscale so YUV->YUV conversions never alter the color matrix or
/// range; only pixel layout/bit depth changes.
fn configure_preserving_scaler(
    context: &mut scaling::Context,
    source: ColorInfo,
) -> Result<()> {
    unsafe {
        let coefficients = if source.space == color::Space::Unspecified {
            std::ptr::null()
        } else {
            let raw: ffi::AVColorSpace = source.space.into();
            ffi::sws_getCoefficients(raw as i32)
        };
        if coefficients.is_null() {
            return Ok(());
        }
        let range_flag = i32::from(source.range == color::Range::JPEG);
        const NEUTRAL: i32 = 1 << 16;
        let result = ffi::sws_setColorspaceDetails(
            context.as_mut_ptr(),
            coefficients,
            range_flag,
            coefficients,
            range_flag,
            NEUTRAL,
            NEUTRAL,
            NEUTRAL,
        );
        if result < 0 {
            bail!("could not configure preserving scaler ({result})");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------- state

struct CopyStream {
    in_index: usize,
    out_index: usize,
    in_time_base: Rational,
    start_ts: Option<i64>,
    end_ts: Option<i64>,
}

fn seconds_to_ticks(seconds: f64, tb: Rational) -> Option<i64> {
    if tb.numerator() <= 0 || tb.denominator() <= 0 {
        return None;
    }
    Some((seconds * tb.denominator() as f64 / tb.numerator() as f64).round() as i64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrimDecision {
    Keep,
    BeforeStart,
    AfterEnd,
}

fn trim_decision(
    ts: Option<i64>,
    start_ts: Option<i64>,
    end_ts: Option<i64>,
) -> TrimDecision {
    if let Some(ts) = ts {
        if start_ts.is_some_and(|start| ts < start) {
            return TrimDecision::BeforeStart;
        }
        if end_ts.is_some_and(|end| ts >= end) {
            return TrimDecision::AfterEnd;
        }
    }
    TrimDecision::Keep
}

struct OverlayConfig {
    mask: Mask,
    chroma: ChromaMask,
    dest_x: usize,
    dest_y: usize,
    range: Range,
    white: bool,
    layout: Layout,
}

#[derive(Default)]
struct Timings {
    decode: Duration,
    overlay: Duration,
    scale: Duration,
    send: Duration,
    receive: Duration,
    write: Duration,
}

struct EncodeState {
    encoder: ffmpeg::codec::encoder::video::Encoder,
    format_scaler: Option<scaling::Context>,
    format_key: Option<(Pixel, u32, u32)>,
    converted: frame::Video,
    last_pts: Option<i64>,
    fallback_pts: i64,
    pts_offset: i64,
    out_index: usize,
    time_base: Rational,
    fps: Rational,
    output_format: Pixel,
    source_color: ColorInfo,
}

// --------------------------------------------------------------------- video

fn process_frame(
    decoded: &mut frame::Video,
    cfg: Option<&OverlayConfig>,
    state: &mut EncodeState,
    octx: &mut format::context::Output,
    timings: &mut Timings,
) -> Result<()> {
    let frame_color = frame_color(decoded, state.source_color);

    let mut work: &mut frame::Video = decoded;

    if work.format() != state.output_format {
        let key = Some((work.format(), work.width(), work.height()));
        if state.format_key != key {
            let mut scaler = scaling::Context::get(
                work.format(),
                work.width(),
                work.height(),
                state.output_format,
                work.width(),
                work.height(),
                scaling::Flags::BICUBIC | scaling::Flags::ACCURATE_RND,
            )
            .context("creating format converter")?;
            configure_preserving_scaler(&mut scaler, frame_color)?;
            state.format_scaler = Some(scaler);
            state.format_key = key;
        }
        let now = Instant::now();
        state
            .format_scaler
            .as_mut()
            .unwrap()
            .run(work, &mut state.converted)
            .context("converting frame pixel format")?;
        timings.scale += now.elapsed();
        set_frame_color(&mut state.converted, frame_color);
        state
            .converted
            .set_pts(work.pts().or_else(|| work.timestamp()));
        work = &mut state.converted;
    }

    set_frame_color(work, frame_color);

    // Pass source timestamps through shifted by the trim offset (monotonic guard only).
    let pts = match work.pts().or_else(|| work.timestamp()) {
        Some(ticks) => ticks - state.pts_offset,
        None => {
            let ticks = state.fallback_pts;
            state.fallback_pts += 1;
            ticks
        }
    };
    let pts = match state.last_pts {
        Some(last) if pts <= last => last + 1,
        _ => pts,
    };
    state.last_pts = Some(pts);
    work.set_pts(Some(pts));
    work.set_kind(picture::Type::None);

    if let Some(cfg) = cfg {
        let now = Instant::now();
        // The decoder may still be predicting later frames from this buffer; drawing
        // into it directly would smear the text across them.
        let writable = unsafe { ffi::av_frame_make_writable(work.as_mut_ptr()) };
        if writable < 0 {
            return Err(ffmpeg::Error::from(writable)).context("copying frame for overlay");
        }
        overlay::apply(
            work,
            &cfg.mask,
            &cfg.chroma,
            cfg.dest_x,
            cfg.dest_y,
            cfg.range,
            cfg.white,
            cfg.layout,
        );
        timings.overlay += now.elapsed();
    }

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
        state.fps,
        timings,
    )
}

fn drain_encoder(
    encoder: &mut ffmpeg::codec::encoder::video::Encoder,
    octx: &mut format::context::Output,
    out_index: usize,
    encoder_time_base: Rational,
    fps: Rational,
    timings: &mut Timings,
) -> Result<()> {
    // write_header can change the stream time base (mp4 uses its own timescale),
    // so packets produced in the encoder time base must be rescaled here.
    let output_time_base = octx
        .stream(out_index)
        .map(|stream| stream.time_base())
        .unwrap_or(encoder_time_base);
    let packet_duration = if fps.numerator() > 0 && fps.denominator() > 0 {
        let ticks = (fps.denominator() as f64 * output_time_base.denominator() as f64)
            / (fps.numerator() as f64 * output_time_base.numerator() as f64);
        ticks.round().max(1.0) as i64
    } else {
        0
    };

    let mut packet = Packet::empty();
    loop {
        let now = Instant::now();
        let result = encoder.receive_packet(&mut packet);
        timings.receive += now.elapsed();
        match result {
            Ok(()) => {
                packet.set_stream(out_index);
                packet.rescale_ts(encoder_time_base, output_time_base);
                if packet.duration() <= 0 && packet_duration > 0 {
                    packet.set_duration(packet_duration);
                }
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

fn choose_encoder<'a>(choice: &'a EncoderChoice, codec_id: CodecId) -> Vec<&'a str> {
    match choice {
        EncoderChoice::Named(name) => {
            let hevc = codec_id == CodecId::HEVC;
            vec![match (name.as_str(), hevc) {
                ("videotoolbox", true) => "hevc_videotoolbox",
                ("videotoolbox", false) => "h264_videotoolbox",
                ("nvenc", true) => "hevc_nvenc",
                ("nvenc", false) => "h264_nvenc",
                ("qsv", true) => "hevc_qsv",
                ("qsv", false) => "h264_qsv",
                (name, _) => name,
            }]
        }
        EncoderChoice::Auto => match codec_id {
            CodecId::HEVC => vec!["libx265", "hevc_videotoolbox", "libx264"],
            CodecId::H264 => vec!["libx264", "h264_videotoolbox"],
            _ => vec!["libx264", "libx265", "h264_videotoolbox"],
        },
    }
}

/// Open the first encoder that accepts the source pixel format without a
/// conversion. If none does, fall back to a lower-depth 4:2:0 format.
#[allow(clippy::too_many_arguments)]
fn open_best_encoder<'a>(
    candidates: &[&'a str],
    width: u32,
    height: u32,
    fps: Rational,
    time_base: Rational,
    aspect: Rational,
    color: ColorInfo,
    source_format: Pixel,
    opts: &Options,
) -> Result<(
    &'a str,
    ffmpeg::Codec,
    ffmpeg::codec::encoder::video::Encoder,
    Pixel,
)> {
    let mut format_candidates: Vec<Pixel> = Vec::new();
    if overlay::Layout::from_format(source_format).is_some() {
        format_candidates.push(source_format);
    }
    for fallback in [Pixel::YUV420P10LE, Pixel::YUV420P] {
        if !format_candidates.contains(&fallback) {
            format_candidates.push(fallback);
        }
    }

    let mut last_error = None;
    for &name in candidates {
        let Some(codec) = encoder::find_by_name(name) else {
            continue;
        };
        for &format in &format_candidates {
            match build_encoder(codec, name, format, width, height, fps, time_base, aspect, color, opts) {
                Ok(encoder) => return Ok((name, codec, encoder, format)),
                Err(error) => last_error = Some(error),
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow!("no usable video encoder found")))
}

#[allow(clippy::too_many_arguments)]
fn build_encoder(
    codec: ffmpeg::Codec,
    name: &str,
    format: Pixel,
    width: u32,
    height: u32,
    fps: Rational,
    time_base: Rational,
    aspect: Rational,
    color: ColorInfo,
    opts: &Options,
) -> Result<ffmpeg::codec::encoder::video::Encoder> {
    let mut video = CodecContext::new_with_codec(codec).encoder().video()?;
    video.set_width(width);
    video.set_height(height);
    video.set_format(format);
    video.set_time_base(time_base);
    video.set_frame_rate(Some(fps));
    video.set_aspect_ratio(aspect);
    video.set_colorspace(color.space);
    video.set_color_range(color.range);
    video.set_color_primaries(color.primaries);
    video.set_color_transfer_characteristic(color.transfer);

    // MP4/MKV and similar store codec headers in the container, not in-band.
    if needs_global_header(&opts.output) {
        unsafe {
            (*video.as_mut_ptr()).flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        }
    }

    let mut options = Dictionary::new();
    options.set("crf", &format!("{}", opts.crf));
    if !opts.preset.is_empty() {
        options.set("preset", &opts.preset);
    }
    if opts.encoder_threads > 0 {
        options.set("threads", &opts.encoder_threads.to_string());
    }

    video
        .open_as_with(codec, options)
        .with_context(|| format!("opening encoder {name} with {format:?}"))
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

fn print_progress(frames: u64, elapsed: Duration) {
    let rate = frames as f64 / elapsed.as_secs_f64().max(1e-9);
    eprint!("\r  {frames} frames  {rate:.1} fps   ");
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

/// Containers whose muxers store a display matrix.
fn keeps_rotation(path: &Path) -> bool {
    is_mp4_family(path)
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
}

fn needs_global_header(path: &Path) -> bool {
    let Ok(name) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    unsafe {
        let format = ffi::av_guess_format(std::ptr::null(), name.as_ptr(), std::ptr::null());
        !format.is_null() && (*format).flags & ffi::AVFMT_GLOBALHEADER as i32 != 0
    }
}

fn set_display_matrix(stream: &mut ffmpeg::StreamMut, matrix: &[u8]) -> Result<()> {
    unsafe {
        let parameters = (*stream.as_mut_ptr()).codecpar;
        let entry = ffi::av_packet_side_data_new(
            &mut (*parameters).coded_side_data,
            &mut (*parameters).nb_coded_side_data,
            ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
            matrix.len(),
            0,
        );
        if entry.is_null() {
            bail!("could not store the rotation in the output");
        }
        std::ptr::copy_nonoverlapping(matrix.as_ptr(), (*entry).data, matrix.len());
    }
    Ok(())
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
    Ok(output.with_file_name(format!(
        ".{stem}.{}.partial.{extension}",
        std::process::id()
    )))
}

/// Embedded so the binary stays self contained; override with `--font`.
const DEFAULT_FONT: &[u8] = include_bytes!("../fonts/B612Mono-Regular.ttf");

#[allow(dead_code)]
fn _check_sample_type() -> Sample {
    Sample::F32(format::sample::Type::Planar)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_source_codec_family() {
        assert_eq!(choose_encoder(&EncoderChoice::Auto, CodecId::HEVC)[0], "libx265");
        assert_eq!(choose_encoder(&EncoderChoice::Auto, CodecId::H264)[0], "libx264");
    }

    #[test]
    fn preserves_explicit_encoder() {
        assert_eq!(
            choose_encoder(&EncoderChoice::Named("libx264".into()), CodecId::HEVC),
            vec!["libx264"]
        );
    }

    #[test]
    fn maps_color_ranges_to_sample_values() {
        assert_eq!(Range::Tv.luma_value(true, 8), 235);
        assert_eq!(Range::Tv.luma_value(true, 10), 940);
        assert_eq!(Range::Pc.luma_value(true, 8), 255);
        assert_eq!(Range::Tv.luma_value(false, 10), 64);
        assert_eq!(Range::chroma_value(10), 512);
    }

    #[test]
    fn trim_decisions_cover_window() {
        let start = Some(300); // 0.5s at 1/600
        let end = Some(900); // 1.5s at 1/600
        assert_eq!(trim_decision(Some(299), start, end), TrimDecision::BeforeStart);
        assert_eq!(trim_decision(Some(300), start, end), TrimDecision::Keep);
        assert_eq!(trim_decision(Some(899), start, end), TrimDecision::Keep);
        assert_eq!(trim_decision(Some(900), start, end), TrimDecision::AfterEnd);
        assert_eq!(trim_decision(None, start, end), TrimDecision::Keep);
        assert_eq!(trim_decision(Some(0), None, None), TrimDecision::Keep);
    }

    #[test]
    fn converts_seconds_to_timebase_ticks() {
        let tb = Rational::new(1, 600);
        assert_eq!(seconds_to_ticks(1.5, tb), Some(900));
        assert_eq!(seconds_to_ticks(0.0, tb), Some(0));
        assert_eq!(seconds_to_ticks(1.0, Rational::new(0, 1)), None);
    }
}
