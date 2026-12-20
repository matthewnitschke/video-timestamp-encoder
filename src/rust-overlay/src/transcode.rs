//! Decode -> overlay -> encode/mux pipeline built directly on libav*.
//!
//! Non-video streams are copied at the packet level, so audio and subtitles are
//! never re-encoded. Passing `--audio-rate` switches to decoding and re-encoding
//! audio into one AAC format instead, and together with `--width`, `--height`
//! and `--fps` every output shares the same stream parameters. That makes a
//! library stream-copyable by `video-concat`, which only remuxes packets.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use ffmpeg::codec::context::Context as CodecContext;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::software::{resampling, scaling};
use ffmpeg::{
    codec, color, encoder, ffi, filter, format, frame, media, picture, ChannelLayout, Dictionary,
    Packet, Rational,
};

use crate::cli::{Color, EncoderChoice, Options};
use crate::mask::{self, Mask};
use crate::overlay::{self, ChromaMask, Range};
use crate::rotate::Rotation;

const MASK_CHROMA_LOG2: u32 = 1;
const AUDIO_BITRATE: u64 = 192_000;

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
    pub audio_rate: Option<u32>,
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
        sar,
        width: source_width,
        height: source_height,
    } = geometry;

    if source_width == 0 || source_height == 0 {
        bail!("could not determine video dimensions");
    }
    if source_width % 2 != 0 || source_height % 2 != 0 {
        bail!(
            "unsupported {source_width}x{source_height} video: yuv420p output needs even dimensions"
        );
    }

    let fps = match opts.fps {
        Some((numerator, denominator)) => Rational::new(
            i32::try_from(numerator).context("fps numerator is too large")?,
            i32::try_from(denominator).context("fps denominator is too large")?,
        ),
        None => source_fps,
    };
    let time_base = Rational::new(fps.denominator(), fps.numerator());

    let display = display_size(source_width, source_height, sar);
    let canvas = resolve_canvas(display.0, display.1, opts.width, opts.height)?;
    let rect = fit(display.0 as f64 / display.1.max(1) as f64, canvas);

    // Every output is limited-range 8-bit yuv420p BT.709 so the whole library
    // shares one pixel format, which `video-concat` needs for its stream-copy
    // fast path. SDR sources only need the scaler's matrix/range conversion;
    // HDR sources (HLG/PQ, BT.2020) are tone-mapped and gamut-converted per
    // frame below so the 8-bit H.264 plays back correctly on SDR players.
    let source_color = ColorInfo {
        space: decoder.color_space(),
        range: decoder.color_range(),
        primaries: decoder.color_primaries(),
        transfer: decoder.color_transfer_characteristic(),
    };
    let output_color = ColorInfo {
        space: color::Space::BT709,
        range: color::Range::MPEG,
        primaries: color::Primaries::BT709,
        transfer: color::TransferCharacteristic::BT709,
    };
    let range = Range::Tv;

    // --------------------------------------------------------------- encoder
    let encoder_name = choose_encoder(&opts.encoder)?;
    let is_software = encoder_name.starts_with("lib");

    // ---------------------------------------------------------------- output
    let temp = temp_path(&opts.output)?;
    let mut octx =
        format::output(&temp).with_context(|| format!("creating output {}", temp.display()))?;

    let codec = encoder::find_by_name(encoder_name)
        .ok_or_else(|| anyhow!("encoder {encoder_name} is not available"))?;

    let video_encoder = build_encoder(
        codec,
        encoder_name,
        canvas.width,
        canvas.height,
        fps,
        time_base,
        is_software,
        &decoder,
        output_color,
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
    if opts.audio_rate.is_none() {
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

    // ----------------------------------------------------------------- audio
    // Streams must exist before the header is written, so open the AAC encoder
    // and add its stream here; packets are muxed once the loop starts.
    let mut audio = match opts.audio_rate {
        Some(rate) => Some(AudioNormalizer::new(
            &mut octx,
            &ictx,
            rate,
            audio_sample_limit(&ictx, rate),
        )?),
        None => None,
    };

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
    let font_bytes = match &opts.font {
        Some(path) => fs::read(path).with_context(|| format!("reading font {}", path.display()))?,
        None => DEFAULT_FONT.to_vec(),
    };
    let font = mask::load_font(&font_bytes)?;

    // The date is burned relative to the visible picture, not the canvas, so a
    // pillarboxed portrait clip keeps the same margin as a full-frame one.
    let font_size = (((rect.width as f64).powi(2) + (rect.height as f64).powi(2)).sqrt()
        / opts.font_size_divisor)
        .round();
    let text_mask = mask::render(&font, date_text, font_size as f32);
    if text_mask.is_empty() {
        bail!("rendered overlay mask is empty");
    }

    let dest_x = rect.x as usize + (rect.width as f64 / opts.margin_divisor) as usize;
    let dest_y = rect.y as usize + (rect.height as f64 / opts.margin_divisor) as usize;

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
    let mut canvas_frame = frame::Video::new(Pixel::YUV420P, canvas.width, canvas.height);
    clear_canvas(&mut canvas_frame, output_color)?;

    let mut state = EncodeState {
        encoder: video_encoder,
        format_scaler: None,
        format_key: None,
        fit_scaler: None,
        fit_key: None,
        tone_mapper: ToneMapper::default(),
        hdr_frame: frame::Video::empty(),
        converted: frame::Video::empty(),
        scaled: frame::Video::empty(),
        canvas: canvas_frame,
        rect,
        clock: FrameClock::new(in_time_base, source_fps, time_base),
        out_index: video_out_index,
        time_base,
        rotation,
        source_color,
        output_color,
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
                    process_frame(&mut decoded, &cfg, &mut state, &mut octx, &mut timings)?;
                }
            } else if let Some(audio) = audio.as_mut() {
                if audio.handles(index) {
                    audio.push_packet(&packet, &mut octx, &mut timings)?;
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

            if !opts.quiet
                && interactive
                && state.clock.next_pts > 0
                && state.clock.next_pts % 60 == 0
            {
                print_progress(state.clock.next_pts, total_frames, started.elapsed());
            }
        }

        // Flush the decoder, then the audio pipeline and the encoder.
        if decoder.send_eof().is_ok() {
            while decoder.receive_frame(&mut decoded).is_ok() {
                process_frame(&mut decoded, &cfg, &mut state, &mut octx, &mut timings)?;
            }
        }
        if let Some(audio) = audio.as_mut() {
            audio.flush_decoder(&mut octx, &mut timings)?;
            audio.flush_resampler(&mut octx, &mut timings)?;
        }
        state.encoder.send_eof().ok();
        drain_encoder(
            &mut state.encoder,
            &mut octx,
            state.out_index,
            state.time_base,
            &mut timings,
        )?;
        if let Some(audio) = audio.as_mut() {
            // Keep audio exactly as long as the encoded video so concatenated
            // clips never drift apart.
            let target = samples_for_frames(state.clock.next_pts, fps, audio.rate);
            audio.pad_to(target, &mut octx, &mut timings)?;
            audio.finish(&mut octx, &mut timings)?;
        }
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
        frames: state.clock.next_pts as u64,
        elapsed,
        decode: timings.decode,
        overlay: timings.overlay,
        send: timings.send,
        receive: timings.receive,
        write: timings.write,
        width: canvas.width,
        height: canvas.height,
        encoder: encoder_name,
        font_size,
        rotation,
        audio_rate: opts.audio_rate,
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
    sar: Rational,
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

    let rotation = Rotation::from_stream(&stream);
    let coded_width = decoder.width();
    let coded_height = decoder.height();
    let sar = normalize_sar(decoder.aspect_ratio());
    let (width, height) = if rotation.swapped() {
        (coded_height, coded_width)
    } else {
        (coded_width, coded_height)
    };

    Ok(InputGeometry {
        video_index: stream.index(),
        decoder,
        source_fps: pick_frame_rate(stream.avg_frame_rate(), stream.rate()),
        in_time_base: stream.time_base(),
        rotation,
        sar,
        width,
        height,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn normalize_sar(sar: Rational) -> Rational {
    if sar.numerator() > 0 && sar.denominator() > 0 {
        sar
    } else {
        Rational::new(1, 1)
    }
}

/// Upright, square-pixel dimensions (the display matrix is already applied).
fn display_size(width: u32, height: u32, sar: Rational) -> (u32, u32) {
    let scale = sar.numerator() as f64 / sar.denominator() as f64;
    if scale > 1.0 {
        ((width as f64 * scale).round() as u32, height)
    } else if scale < 1.0 {
        (width, (height as f64 / scale).round() as u32)
    } else {
        (width, height)
    }
}

fn resolve_canvas(
    display_width: u32,
    display_height: u32,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<Size> {
    let aspect = display_width as f64 / display_height.max(1) as f64;
    let size = match (width, height) {
        (Some(width), Some(height)) => Size { width, height },
        (Some(width), None) => Size {
            width,
            height: even_ceil(width as f64 / aspect.max(1e-6)),
        },
        (None, Some(height)) => Size {
            width: even_ceil(height as f64 * aspect.max(1e-6)),
            height,
        },
        (None, None) => Size {
            width: even_ceil(display_width as f64),
            height: even_ceil(display_height as f64),
        },
    };

    if size.width < 2 || size.height < 2 {
        bail!("canvas {}x{} is too small", size.width, size.height);
    }
    Ok(size)
}

/// Fit a source with the given display aspect ratio inside `canvas`, centred.
fn fit(display_aspect: f64, canvas: Size) -> Rect {
    let canvas_aspect = canvas.width as f64 / canvas.height as f64;
    let (width, height) = if display_aspect >= canvas_aspect {
        (
            canvas.width,
            even_floor(canvas.width as f64 / display_aspect.max(1e-6)),
        )
    } else {
        (
            even_floor(canvas.height as f64 * display_aspect.max(1e-6)),
            canvas.height,
        )
    };
    let width = width.clamp(2, canvas.width);
    let height = height.clamp(2, canvas.height);
    Rect {
        x: even_floor((canvas.width - width) as f64 / 2.0),
        y: even_floor((canvas.height - height) as f64 / 2.0),
        width,
        height,
    }
}

fn even_floor(value: f64) -> u32 {
    (value.max(0.0).round() as u32) & !1
}

fn even_ceil(value: f64) -> u32 {
    ((value.max(0.0).ceil() as u32) + 1) & !1
}

/// Reset the canvas to black so letterbox bars stay clean. The canvas is only
/// cleared once: the picture rect never moves during a run.
fn clear_canvas(frame: &mut frame::Video, color: ColorInfo) -> Result<()> {
    unsafe {
        if ffi::av_frame_make_writable(frame.as_mut_ptr()) < 0 {
            bail!("could not make canvas frame writable");
        }
    }
    let black = if color.range == color::Range::JPEG {
        0
    } else {
        16
    };
    for plane in 0..3 {
        let length = frame.stride(plane) * frame.plane_height(plane) as usize;
        frame.data_mut(plane)[..length].fill(if plane == 0 { black } else { 128 });
    }
    set_frame_color(frame, color);
    Ok(())
}

/// Source colour tags, using sensible defaults when the stream leaves them
/// unspecified. HD footage defaults to BT.709, SD to BT.470BG.
#[derive(Clone, Copy, Debug)]
struct ColorInfo {
    space: color::Space,
    range: color::Range,
    primaries: color::Primaries,
    transfer: color::TransferCharacteristic,
}

fn with_fallback(color: ColorInfo, width: u32, height: u32) -> ColorInfo {
    let hd = width >= 1280 || height >= 720;
    ColorInfo {
        space: if color.space == color::Space::Unspecified {
            if hd {
                color::Space::BT709
            } else {
                color::Space::BT470BG
            }
        } else {
            color.space
        },
        range: if color.range == color::Range::Unspecified {
            color::Range::MPEG
        } else {
            color.range
        },
        primaries: if color.primaries == color::Primaries::Unspecified {
            color::Primaries::BT709
        } else {
            color.primaries
        },
        transfer: if color.transfer == color::TransferCharacteristic::Unspecified {
            color::TransferCharacteristic::BT709
        } else {
            color.transfer
        },
    }
}

fn set_frame_color(frame: &mut frame::Video, color: ColorInfo) {
    frame.set_color_space(color.space);
    frame.set_color_range(color.range);
    frame.set_color_primaries(color.primaries);
    frame.set_color_transfer_characteristic(color.transfer);
}

/// Prefer per-frame metadata from the decoder, falling back to probe metadata.
fn source_color(frame: &frame::Video, probed: ColorInfo, width: u32, height: u32) -> ColorInfo {
    let mut probed = probed;
    if matches!(
        frame.format(),
        Pixel::YUVJ420P | Pixel::YUVJ422P | Pixel::YUVJ444P | Pixel::YUVJ440P | Pixel::YUVJ411P
    ) {
        probed.range = color::Range::JPEG;
    }
    with_fallback(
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
        },
        width,
        height,
    )
}

/// Make swscale convert between source and project colour matrices/ranges.
fn configure_scaler(
    context: &mut scaling::Context,
    source: ColorInfo,
    destination: ColorInfo,
) -> Result<()> {
    unsafe {
        let inverse = coefficients(source.space);
        let forward = coefficients(destination.space);
        if inverse.is_null() || forward.is_null() {
            bail!("this ffmpeg build has no colour conversion coefficients");
        }
        const NEUTRAL: i32 = 1 << 16;
        let result = ffi::sws_setColorspaceDetails(
            context.as_mut_ptr(),
            inverse,
            range_flag(source.range),
            forward,
            range_flag(destination.range),
            NEUTRAL,
            NEUTRAL,
            NEUTRAL,
        );
        if result < 0 {
            bail!("could not configure colour conversion ({result})");
        }
    }
    Ok(())
}

fn coefficients(space: color::Space) -> *const i32 {
    let mut space = space;
    if space == color::Space::Unspecified || space == color::Space::BT2020CL {
        space = color::Space::BT709;
    }
    let raw: ffi::AVColorSpace = space.into();
    unsafe { ffi::sws_getCoefficients(raw as i32) }
}

fn range_flag(range: color::Range) -> i32 {
    i32::from(range == color::Range::JPEG)
}

fn scale_matrix_name(space: color::Space) -> &'static str {
    match space {
        color::Space::BT2020NCL | color::Space::BT2020CL => "bt2020",
        color::Space::BT709 => "bt709",
        color::Space::FCC => "fcc",
        color::Space::SMPTE240M => "smpte240m",
        color::Space::BT470BG | color::Space::SMPTE170M => "bt601",
        _ => "bt709",
    }
}

fn scale_range_name(range: color::Range) -> &'static str {
    match range {
        color::Range::JPEG => "pc",
        _ => "tv",
    }
}

fn build_to_rgb_graph(key: ColorKey, color: ColorInfo) -> Result<filter::Graph> {
    let pix_fmt = key
        .format
        .descriptor()
        .map(|d| d.name())
        .ok_or_else(|| anyhow!("source pixel format has no descriptor"))?;
    let source_args = format!(
        "video_size={}x{}:pix_fmt={pix_fmt}:time_base=1/1:pixel_aspect=1/1",
        key.width, key.height
    );
    let scale_args = format!(
        "in_range={}:in_color_matrix={}:out_range=pc:flags=bicubic+accurate_rnd",
        scale_range_name(color.range),
        scale_matrix_name(color.space)
    );

    let mut graph = filter::Graph::new();
    let buffer = filter::find("buffer").ok_or_else(|| anyhow!("missing buffer filter"))?;
    let scale = filter::find("scale").ok_or_else(|| anyhow!("missing scale filter"))?;
    let format_filter = filter::find("format").ok_or_else(|| anyhow!("missing format filter"))?;
    let buffersink =
        filter::find("buffersink").ok_or_else(|| anyhow!("missing buffersink filter"))?;

    let mut source = graph.add(&buffer, "in", &source_args)?;
    let mut scale_ctx = graph.add(&scale, "scale", &scale_args)?;
    let mut fmt = graph.add(&format_filter, "fmt", "pix_fmts=rgb48le")?;
    let mut sink = graph.add(&buffersink, "out", "")?;
    source.link(0, &mut scale_ctx, 0);
    scale_ctx.link(0, &mut fmt, 0);
    fmt.link(0, &mut sink, 0);
    graph
        .validate()
        .context("validating RGB tone-map graph")?;
    Ok(graph)
}

fn build_to_yuv_graph(key: ColorKey) -> Result<filter::Graph> {
    let source_args = format!(
        "video_size={}x{}:pix_fmt=rgb48le:time_base=1/1:pixel_aspect=1/1",
        key.width, key.height
    );
    // The RGB values are already encoded as BT.709 (we do the OETF ourselves).
    // Convert full-range RGB to limited-range BT.709 yuv420p without changing
    // the transfer function.
    let scale_args = "in_range=pc:out_range=tv:out_color_matrix=bt709:flags=bicubic+accurate_rnd";

    let mut graph = filter::Graph::new();
    let buffer = filter::find("buffer").ok_or_else(|| anyhow!("missing buffer filter"))?;
    let scale = filter::find("scale").ok_or_else(|| anyhow!("missing scale filter"))?;
    let format_filter = filter::find("format").ok_or_else(|| anyhow!("missing format filter"))?;
    let buffersink =
        filter::find("buffersink").ok_or_else(|| anyhow!("missing buffersink filter"))?;

    let mut source = graph.add(&buffer, "in", &source_args)?;
    let mut scale_ctx = graph.add(&scale, "scale", scale_args)?;
    let mut fmt = graph.add(&format_filter, "fmt", "pix_fmts=yuv420p")?;
    let mut sink = graph.add(&buffersink, "out", "")?;
    source.link(0, &mut scale_ctx, 0);
    scale_ctx.link(0, &mut fmt, 0);
    fmt.link(0, &mut sink, 0);
    graph
        .validate()
        .context("validating YUV tone-map graph")?;
    Ok(graph)
}

/// True when an SDR BT.709 player would misinterpret the source, so the frame
/// needs a transfer/primaries conversion (HLG/PQ or a wide-gamut BT.2020
/// source) instead of just the scaler's YUV matrix conversion.
fn needs_color_convert(color: ColorInfo) -> bool {
    matches!(
        color.transfer,
        color::TransferCharacteristic::SMPTE2084
            | color::TransferCharacteristic::ARIB_STD_B67
            | color::TransferCharacteristic::SMPTE428
    ) || color.primaries == color::Primaries::BT2020
}

/// Key that determines when the tone-mapping scalers and lookup tables must be
/// rebuilt: the source pixel format/geometry and its colour description.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ColorKey {
    format: Pixel,
    width: u32,
    height: u32,
    space: color::Space,
    range: color::Range,
    primaries: color::Primaries,
    transfer: color::TransferCharacteristic,
}

/// SDR white in the HLG/PQ luminance domain. BT.2408 puts diffuse/graphics
/// white at ~203 cd/m²; mapping that to SDR white keeps mid-tones at the
/// brightness viewers expect while the shoulder rolls highlights off.
const TONE_REFERENCE_WHITE: f32 = 203.0;
const TONE_HLG_PEAK: f32 = 1000.0;
const TONE_PQ_PEAK: f32 = 1000.0;
const DECODE_LUT_SIZE: usize = 65536;
const OETF_LUT_SIZE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferKind {
    /// Hybrid Log-Gamma: a scene-linear signal plus the BT.2100 OOTF.
    Hlg,
    /// Perceptual Quantizer: signal carries absolute luminance directly.
    Pq,
    /// Already SDR; only gamut conversion is needed.
    Sdr,
}

/// Converts HDR (HLG/PQ, BT.2020) frames into limited-range BT.709 SDR.
///
/// `swscale` can only convert the YUV matrix and range, not the transfer
/// function or primaries, and libavfilter's `colorspace` filter does not
/// understand HLG/PQ. So the transfer/gamut work happens here:
///
/// 1. `swscale` maps the source YUV into full-range 16-bit RGB, giving the
///    encoded R'G'B' signal.
/// 2. The signal is linearised (HLG inverse OETF / PQ EOTF), tone-mapped by
///    luminance into SDR, gamut-mapped from BT.2020 to BT.709 and re-encoded
///    with the BT.709 OETF.
/// 3. `swscale` converts the encoded RGB back to limited-range yuv420p.
///
/// Without this an 8-bit H.264 stream that still carries HLG/BT.2020 tags is
/// decoded as SDR by most players, so portrait phone clips look washed out
/// with shifted hues.
struct ToneMapper {
    key: Option<ColorKey>,
    to_rgb: Option<filter::Graph>,
    to_yuv: Option<filter::Graph>,
    rgb: frame::Video,
    decode: Vec<f32>,
    ootf: Vec<f32>,
    oetf: Vec<u16>,
    kind: TransferKind,
    gamut: bool,
}

impl Default for ToneMapper {
    fn default() -> Self {
        ToneMapper {
            key: None,
            to_rgb: None,
            to_yuv: None,
            rgb: frame::Video::empty(),
            decode: Vec::new(),
            ootf: Vec::new(),
            oetf: Vec::new(),
            kind: TransferKind::Sdr,
            gamut: false,
        }
    }
}

impl ToneMapper {
    fn convert(
        &mut self,
        input: &mut frame::Video,
        output: &mut frame::Video,
        color: ColorInfo,
    ) -> Result<()> {
        let key = ColorKey {
            format: input.format(),
            width: input.width(),
            height: input.height(),
            space: color.space,
            range: color.range,
            primaries: color.primaries,
            transfer: color.transfer,
        };
        if self.key != Some(key) {
            self.build(key, color)?;
            self.key = Some(key);
        }

        let to_rgb = self.to_rgb.as_mut().expect("built above");
        {
            let mut context = to_rgb.get("in").expect("buffer source");
            context
                .source()
                .add(&**input)
                .context("feeding frame to RGB converter")?;
        }
        {
            let mut context = to_rgb.get("out").expect("buffer sink");
            context
                .sink()
                .frame(&mut self.rgb)
                .context("reading frame from RGB converter")?;
        }

        self.transform();

        let to_yuv = self.to_yuv.as_mut().expect("built above");
        {
            let mut context = to_yuv.get("in").expect("buffer source");
            context
                .source()
                .add(&self.rgb)
                .context("feeding tone-mapped RGB to converter")?;
        }
        {
            let mut context = to_yuv.get("out").expect("buffer sink");
            context
                .sink()
                .frame(output)
                .context("reading tone-mapped frame")?;
        }

        // Pin the tags: rotation and the fit scaler must treat this frame as
        // BT.709, not inherit the original HLG/BT.2020 description.
        set_frame_color(
            output,
            ColorInfo {
                space: color::Space::BT709,
                range: color::Range::MPEG,
                primaries: color::Primaries::BT709,
                transfer: color::TransferCharacteristic::BT709,
            },
        );
        Ok(())
    }

    fn build(&mut self, key: ColorKey, color: ColorInfo) -> Result<()> {
        self.to_rgb = Some(build_to_rgb_graph(key, color)?);
        self.to_yuv = Some(build_to_yuv_graph(key)?);

        self.kind = match color.transfer {
            color::TransferCharacteristic::ARIB_STD_B67 => TransferKind::Hlg,
            color::TransferCharacteristic::SMPTE2084 => TransferKind::Pq,
            _ => TransferKind::Sdr,
        };
        self.gamut = color.primaries == color::Primaries::BT2020;

        // Encoded 16-bit value -> linear light.
        self.decode.resize(DECODE_LUT_SIZE, 0.0);
        for (i, value) in self.decode.iter_mut().enumerate() {
            let e = i as f64 / (DECODE_LUT_SIZE as f64 - 1.0);
            *value = match self.kind {
                TransferKind::Hlg => hlg_inverse(e) as f32,
                TransferKind::Pq => (pq_inverse(e) / 10_000.0) as f32,
                TransferKind::Sdr => bt709_inverse(e) as f32,
            };
        }

        // Linear luminance -> absolute luminance in cd/m² (the OOTF for HLG).
        self.ootf.resize(OETF_LUT_SIZE + 1, 0.0);
        for (i, value) in self.ootf.iter_mut().enumerate() {
            let ys = i as f64 / OETF_LUT_SIZE as f64;
            *value = match self.kind {
                TransferKind::Hlg => (TONE_HLG_PEAK as f64 * ys.powf(1.2)) as f32,
                TransferKind::Pq => (10_000.0 * ys) as f32,
                TransferKind::Sdr => ys as f32,
            };
        }

        // Linear light -> BT.709 encoded, as 16-bit full-range RGB.
        self.oetf.resize(OETF_LUT_SIZE + 1, 0);
        for (i, value) in self.oetf.iter_mut().enumerate() {
            let linear = i as f64 / OETF_LUT_SIZE as f64;
            *value = (bt709_oetf(linear) * 65535.0 + 0.5) as u16;
        }

        // Size may have changed, so let `run` allocate a fresh RGB frame.
        self.rgb = frame::Video::empty();
        Ok(())
    }

    fn transform(&mut self) {
        let width = self.rgb.width() as usize;
        let height = self.rgb.height() as usize;
        let row = self.rgb.stride(0) / 2; // u16 per row
        let decode = &self.decode;
        let ootf = &self.ootf;
        let oetf = &self.oetf;
        let kind = self.kind;
        let gamut = self.gamut;
        let peak = match kind {
            TransferKind::Pq => TONE_PQ_PEAK,
            _ => TONE_HLG_PEAK,
        };

        let data = self.rgb.data_mut(0);
        let base = data.as_mut_ptr() as *mut u16;
        for y in 0..height {
            // SAFETY: `base` points at the writable RGB48 plane, whose stride
            // and height were read from the same frame.
            let line = unsafe { std::slice::from_raw_parts_mut(base.add(y * row), width * 3) };
            for px in line.chunks_exact_mut(3) {
                let (mut r, mut g, mut b) = (
                    decode[px[0] as usize],
                    decode[px[1] as usize],
                    decode[px[2] as usize],
                );

                if kind != TransferKind::Sdr {
                    let ys = 0.2627 * r + 0.6780 * g + 0.0593 * b;
                    if ys > 1e-6 {
                        let idx = ((ys * OETF_LUT_SIZE as f32) as usize).min(OETF_LUT_SIZE);
                        let x = ootf[idx] / TONE_REFERENCE_WHITE;
                        let target = if x <= 1.0 {
                            // Map HLG diffuse/reference white (203 nits) to SDR white.
                            x
                        } else {
                            // Soft shoulder for highlights above reference white.
                            // Compresses [1, peak/ref] into [1, 1.15) then clamps to 1.0,
                            // preserving mid-tones while rolling off specular highlights.
                            let over = x - 1.0;
                            (1.0 + 0.15 * (1.0 - (-over / 0.15).exp())).min(1.0)
                        };
                        // Scaling scene-linear RGB by target/ys applies both the
                        // OOTF gain and the tone-map compression in one step.
                        let scale = target / ys;
                        r *= scale;
                        g *= scale;
                        b *= scale;
                    } else {
                        r = 0.0;
                        g = 0.0;
                        b = 0.0;
                    }
                }

                if gamut {
                    let (nr, ng, nb) = bt2020_to_bt709(r, g, b);
                    r = nr;
                    g = ng;
                    b = nb;
                }

                px[0] = oetf[(r.clamp(0.0, 1.0) * OETF_LUT_SIZE as f32) as usize];
                px[1] = oetf[(g.clamp(0.0, 1.0) * OETF_LUT_SIZE as f32) as usize];
                px[2] = oetf[(b.clamp(0.0, 1.0) * OETF_LUT_SIZE as f32) as usize];
            }
        }
    }
}

fn hlg_inverse(e: f64) -> f64 {
    const A: f64 = 0.17883277;
    const B: f64 = 1.0 - 4.0 * A;
    let c = 0.5 - A * (4.0 * A).ln();
    if e <= 0.5 {
        e * e / 3.0
    } else {
        (((e - c) / A).exp() + B) / 12.0
    }
}

/// PQ EOTF: encoded signal -> absolute luminance in cd/m².
fn pq_inverse(e: f64) -> f64 {
    const M1: f64 = 0.1593017578125;
    const M2: f64 = 78.84375;
    const C1: f64 = 0.8359375;
    const C2: f64 = 18.8515625;
    const C3: f64 = 18.6875;
    let p = e.powf(1.0 / M2);
    let numerator = (p - C1).max(0.0);
    let denominator = C2 - C3 * p;
    if denominator <= 1e-9 {
        return 10_000.0;
    }
    10_000.0 * (numerator / denominator).powf(1.0 / M1)
}

fn bt709_inverse(e: f64) -> f64 {
    if e < 4.5 * 0.018 {
        e / 4.5
    } else {
        ((e + 0.099) / 1.099).powf(1.0 / 0.45)
    }
}

fn bt709_oetf(linear: f64) -> f64 {
    if linear < 0.018 {
        4.5 * linear
    } else {
        1.099 * linear.powf(0.45) - 0.099
    }
}

fn bt2020_to_bt709(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    (
        1.6605 * r - 0.5876 * g - 0.0728 * b,
        -0.1246 * r + 1.1329 * g - 0.0083 * b,
        -0.0182 * r - 0.1006 * g + 1.1187 * b,
    )
}

// ---------------------------------------------------------------------- state

struct CopyStream {
    in_index: usize,
    out_index: usize,
    in_time_base: Rational,
}

struct EncodeState {
    encoder: ffmpeg::codec::encoder::video::Encoder,
    format_scaler: Option<scaling::Context>,
    format_key: Option<(Pixel, u32, u32)>,
    fit_scaler: Option<scaling::Context>,
    fit_key: Option<(Pixel, u32, u32)>,
    tone_mapper: ToneMapper,
    hdr_frame: frame::Video,
    converted: frame::Video,
    scaled: frame::Video,
    canvas: frame::Video,
    rect: Rect,
    clock: FrameClock,
    out_index: usize,
    time_base: Rational,
    rotation: Rotation,
    source_color: ColorInfo,
    output_color: ColorInfo,
}

/// Maps decoded presentation timestamps onto a fixed output frame rate.
///
/// Frames whose timestamps land between output slots are duplicated, and
/// frames that arrive faster than the output rate are dropped, which is what
/// an editor's frame-rate conform does. Files without timestamps fall back to
/// the frame counter at the source rate.
struct FrameClock {
    first_pts: Option<i64>,
    frame_index: i64,
    next_pts: i64,
    in_time_base: Rational,
    fallback_time_base: Rational,
    out_time_base: Rational,
    max_jump: i64,
}

impl FrameClock {
    fn new(in_time_base: Rational, source_fps: Rational, out_time_base: Rational) -> Self {
        let fallback_time_base = if source_fps.numerator() > 0 && source_fps.denominator() > 0 {
            Rational::new(source_fps.denominator(), source_fps.numerator())
        } else {
            out_time_base
        };
        let out_fps = if out_time_base.numerator() > 0 {
            out_time_base.denominator() as f64 / out_time_base.numerator() as f64
        } else {
            30.0
        };
        FrameClock {
            first_pts: None,
            frame_index: 0,
            next_pts: 0,
            in_time_base,
            fallback_time_base,
            out_time_base,
            max_jump: (out_fps * 60.0).round().max(1.0) as i64,
        }
    }

    /// Output frame index the decoded frame belongs at. A corrupt timestamp
    /// cannot make the encoder emit more than a minute of duplicates.
    fn target(&mut self, timestamp: Option<i64>) -> i64 {
        let index = self.frame_index;
        self.frame_index += 1;
        let target = match timestamp {
            Some(ticks) => {
                let first = *self.first_pts.get_or_insert(ticks);
                rescale(ticks - first, self.in_time_base, self.out_time_base)
            }
            None => rescale(index, self.fallback_time_base, self.out_time_base),
        };
        target.min(self.next_pts + self.max_jump)
    }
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
    scale: Duration,
    send: Duration,
    receive: Duration,
    write: Duration,
    audio: Duration,
    audio_send: Duration,
    audio_write: Duration,
}

// --------------------------------------------------------------------- video

fn process_frame(
    decoded: &mut frame::Video,
    cfg: &OverlayConfig,
    state: &mut EncodeState,
    octx: &mut format::context::Output,
    timings: &mut Timings,
) -> Result<()> {
    let target = state.clock.target(decoded.timestamp());

    while state.clock.next_pts <= target {
        render_frame(decoded, cfg, state, timings)?;

        let pts = state.clock.next_pts;
        state.clock.next_pts += 1;
        state.canvas.set_pts(Some(pts));
        state.canvas.set_kind(picture::Type::None);

        let now = Instant::now();
        state
            .encoder
            .send_frame(&state.canvas)
            .context("submitting frame to encoder")?;
        timings.send += now.elapsed();

        drain_encoder(
            &mut state.encoder,
            octx,
            state.out_index,
            state.time_base,
            timings,
        )?;
    }
    Ok(())
}

/// Normalize the decoded frame, fit it into the canvas rect and burn the date.
fn render_frame(
    decoded: &mut frame::Video,
    cfg: &OverlayConfig,
    state: &mut EncodeState,
    timings: &mut Timings,
) -> Result<()> {
    // Phone clips are frequently HDR (HLG/PQ, BT.2020). Re-encoding them as
    // 8-bit yuv420p while keeping the HDR tags makes SDR players render them
    // washed out with shifted hues. Tone-map them into BT.709 first; the
    // scalers below then only have to resize.
    let decoded_color = source_color(decoded, state.source_color, decoded.width(), decoded.height());
    let convert_color = needs_color_convert(decoded_color);
    if convert_color {
        state
            .tone_mapper
            .convert(decoded, &mut state.hdr_frame, decoded_color)?;
    }
    let decoded: &mut frame::Video = if convert_color {
        &mut state.hdr_frame
    } else {
        decoded
    };

    // Normalize to 8-bit 4:2:0, keeping the source colour tags so the scaler
    // can convert to the project's limited-range output below.
    let source_format = decoded.format();
    let decoded_color = source_color(
        decoded,
        state.source_color,
        decoded.width(),
        decoded.height(),
    );
    let normalized: &mut frame::Video = match source_format {
        Pixel::YUV420P | Pixel::YUVJ420P => {
            if source_format == Pixel::YUVJ420P {
                // `yuvj420p` is `yuv420p` with a full-range tag: same layout.
                decoded.set_format(Pixel::YUV420P);
            }
            decoded
        }
        _ => {
            let key = Some((source_format, decoded.width(), decoded.height()));
            if state.format_key != key {
                let mut scaler = scaling::Context::get(
                    source_format,
                    decoded.width(),
                    decoded.height(),
                    Pixel::YUV420P,
                    decoded.width(),
                    decoded.height(),
                    scaling::Flags::BICUBIC | scaling::Flags::ACCURATE_RND,
                )
                .context("creating format converter")?;
                configure_scaler(&mut scaler, decoded_color, decoded_color)?;
                state.format_scaler = Some(scaler);
                state.format_key = key;
            }
            let now = Instant::now();
            state
                .format_scaler
                .as_mut()
                .unwrap()
                .run(decoded, &mut state.converted)
                .context("converting frame to yuv420p")?;
            timings.scale += now.elapsed();
            &mut state.converted
        }
    };

    let mut upright = state.rotation.apply(normalized)?;
    let work: &mut frame::Video = upright.as_mut().unwrap_or(normalized);

    let fit_key = Some((work.format(), work.width(), work.height()));
    if state.fit_key != fit_key {
        let mut scaler = scaling::Context::get(
            work.format(),
            work.width(),
            work.height(),
            Pixel::YUV420P,
            state.rect.width,
            state.rect.height,
            scaling::Flags::LANCZOS | scaling::Flags::ACCURATE_RND,
        )
        .context("creating scaler")?;
        let work_color = source_color(
            work,
            if convert_color {
                state.output_color
            } else {
                state.source_color
            },
            work.width(),
            work.height(),
        );
        configure_scaler(&mut scaler, work_color, state.output_color)?;
        state.fit_scaler = Some(scaler);
        state.fit_key = fit_key;
    }
    let now = Instant::now();
    state
        .fit_scaler
        .as_mut()
        .unwrap()
        .run(work, &mut state.scaled)
        .context("scaling frame to canvas")?;
    set_frame_color(&mut state.scaled, state.output_color);
    timings.scale += now.elapsed();

    let rect = state.rect;
    unsafe {
        if ffi::av_frame_make_writable(state.canvas.as_mut_ptr()) < 0 {
            bail!("could not make canvas frame writable");
        }
    }
    for plane in 0..3 {
        let width = state.scaled.plane_width(plane) as usize;
        let height = state.scaled.plane_height(plane) as usize;
        let src_stride = state.scaled.stride(plane);
        let dst_stride = state.canvas.stride(plane);
        let divisor = if plane == 0 { 1 } else { 2 };
        let dst_x = (rect.x / divisor) as usize;
        let dst_y = (rect.y / divisor) as usize;
        let src = state.scaled.data(plane);
        let dst = state.canvas.data_mut(plane);
        for row in 0..height {
            let from = row * src_stride;
            let to = (dst_y + row) * dst_stride + dst_x;
            dst[to..to + width].copy_from_slice(&src[from..from + width]);
        }
    }

    let now = Instant::now();
    overlay::apply(
        &mut state.canvas,
        &cfg.mask,
        &cfg.chroma,
        cfg.dest_x,
        cfg.dest_y,
        cfg.range,
        cfg.white,
    );
    timings.overlay += now.elapsed();
    Ok(())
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

// --------------------------------------------------------------------- audio

struct AudioNormalizer {
    decoder: Option<(usize, ffmpeg::codec::decoder::Audio)>,
    encoder: ffmpeg::codec::encoder::audio::Encoder,
    out_index: usize,
    rate: u32,
    time_base: Rational,
    resampler: Option<Resampler>,
    buffer: AudioSamples,
    filled: i64,
    limit: i64,
    next_pts: i64,
}

struct Resampler {
    context: resampling::Context,
    in_format: Sample,
    in_layout_bits: u64,
    in_channels: u16,
    in_rate: u32,
}

struct AudioSamples {
    left: Vec<f32>,
    right: Vec<f32>,
    frame_size: usize,
}

impl AudioSamples {
    fn append(&mut self, frame: &frame::Audio, count: usize) {
        self.left.extend_from_slice(&frame.plane::<f32>(0)[..count]);
        if frame.channels() > 1 {
            self.right
                .extend_from_slice(&frame.plane::<f32>(1)[..count]);
        } else {
            self.right.resize(self.left.len(), 0.0);
        }
    }

    fn pad(&mut self, count: usize) {
        self.left.resize(self.left.len() + count, 0.0);
        self.right.resize(self.right.len() + count, 0.0);
    }
}

impl AudioNormalizer {
    fn new(
        octx: &mut format::context::Output,
        ictx: &format::context::Input,
        rate: u32,
        limit: i64,
    ) -> Result<Self> {
        let codec = encoder::find_by_name("aac")
            .ok_or_else(|| anyhow!("this ffmpeg build has no AAC encoder"))?;
        let time_base = Rational::new(1, rate as i32);
        let mut audio_ctx = CodecContext::new_with_codec(codec).encoder().audio()?;
        audio_ctx.set_rate(rate as i32);
        audio_ctx.set_format(Sample::F32(format::sample::Type::Planar));
        audio_ctx.set_channel_layout(ChannelLayout::STEREO);
        audio_ctx.set_time_base(time_base);
        audio_ctx.set_bit_rate(AUDIO_BITRATE as usize);
        let encoder = audio_ctx
            .open_as_with(codec, Dictionary::new())
            .context("opening AAC encoder")?;
        let frame_size = encoder.frame_size().max(1) as usize;

        let out_index;
        {
            let mut stream = octx.add_stream(codec).context("adding audio stream")?;
            stream.set_time_base(time_base);
            stream.set_parameters(&encoder);
            out_index = stream.index();
        }

        let decoder = match ictx.streams().best(media::Type::Audio) {
            Some(stream) => {
                let index = stream.index();
                let ctx = CodecContext::from_parameters(stream.parameters())
                    .context("creating audio decoder")?;
                let decoder = ctx.decoder().audio().context("opening audio decoder")?;
                Some((index, decoder))
            }
            None => None,
        };

        Ok(AudioNormalizer {
            decoder,
            encoder,
            out_index,
            rate,
            time_base,
            resampler: None,
            buffer: AudioSamples {
                left: Vec::new(),
                right: Vec::new(),
                frame_size,
            },
            filled: 0,
            limit,
            next_pts: 0,
        })
    }

    fn handles(&self, index: usize) -> bool {
        self.decoder
            .as_ref()
            .map(|(audio_index, _)| *audio_index == index)
            .unwrap_or(false)
    }

    fn push_packet(
        &mut self,
        packet: &Packet,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        if let Some((_, decoder)) = self.decoder.as_mut() {
            let now = Instant::now();
            let _ = decoder.send_packet(packet);
            timings.decode += now.elapsed();
        }
        loop {
            let mut decoded = frame::Audio::empty();
            let received = match self.decoder.as_mut() {
                Some((_, decoder)) => {
                    let now = Instant::now();
                    let ok = decoder.receive_frame(&mut decoded).is_ok();
                    timings.decode += now.elapsed();
                    ok
                }
                None => false,
            };
            if !received {
                break;
            }
            self.push_frame(&decoded, octx, timings)?;
        }
        Ok(())
    }

    fn flush_decoder(
        &mut self,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        if let Some((_, decoder)) = self.decoder.as_mut() {
            decoder.send_eof().ok();
        }
        loop {
            let mut decoded = frame::Audio::empty();
            let received = match self.decoder.as_mut() {
                Some((_, decoder)) => decoder.receive_frame(&mut decoded).is_ok(),
                None => false,
            };
            if !received {
                break;
            }
            self.push_frame(&decoded, octx, timings)?;
        }
        Ok(())
    }

    fn push_frame(
        &mut self,
        decoded: &frame::Audio,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        if self.filled >= self.limit {
            return Ok(());
        }
        self.ensure_resampler(decoded, octx, timings)?;

        let mut output = self.make_output(decoded.samples());
        let now = Instant::now();
        if self
            .resampler
            .as_mut()
            .unwrap()
            .context
            .run(decoded, &mut output)
            .is_ok()
        {
            timings.audio += now.elapsed();
            return self.append_output(&output, octx, timings);
        }

        // The decoder changed parameters the frame does not advertise.
        self.flush_resampler(octx, timings)?;
        self.rebuild_resampler(decoded)?;
        output = self.make_output(decoded.samples());
        let now = Instant::now();
        match self
            .resampler
            .as_mut()
            .unwrap()
            .context
            .run(decoded, &mut output)
        {
            Ok(_) => {
                timings.audio += now.elapsed();
                self.append_output(&output, octx, timings)
            }
            Err(error) => {
                eprintln!(
                    "warning: dropping audio frame due to resample error ({error:?}); format={:?} rate={} channels={}",
                    decoded.format(),
                    decoded.rate(),
                    decoded.channels(),
                );
                // Dropping one frame is better than aborting the whole file;
                // missing audio is padded with silence at the end.
                Ok(())
            }
        }
    }

    fn make_output(&self, in_samples: usize) -> frame::Audio {
        let capacity = (in_samples as u64 * self.rate as u64
            / self
                .resampler
                .as_ref()
                .map(|r| r.in_rate.max(1))
                .unwrap_or(self.rate) as u64
            + 512) as usize;
        frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            capacity.max(1),
            ChannelLayout::STEREO,
        )
    }

    fn ensure_resampler(
        &mut self,
        decoded: &frame::Audio,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        let (layout, layout_bits, channels) =
            normalize_layout(decoded.channel_layout(), decoded.channels());
        let format = decoded.format();
        let rate = if decoded.rate() > 0 {
            decoded.rate()
        } else {
            self.rate
        };

        let same = self
            .resampler
            .as_ref()
            .map(|r| {
                r.in_format == format
                    && r.in_layout_bits == layout_bits
                    && r.in_channels == channels
                    && r.in_rate == rate
            })
            .unwrap_or(false);
        if same {
            return Ok(());
        }

        // Flush buffered samples before switching formats mid-stream.
        self.flush_resampler(octx, timings)?;
        self.resampler = Some(Resampler {
            context: make_resampler(format, layout, rate, self.rate)?,
            in_format: format,
            in_layout_bits: layout_bits,
            in_channels: channels,
            in_rate: rate,
        });
        Ok(())
    }

    fn rebuild_resampler(&mut self, decoded: &frame::Audio) -> Result<()> {
        let (layout, layout_bits, channels) =
            normalize_layout(decoded.channel_layout(), decoded.channels());
        let format = decoded.format();
        let rate = if decoded.rate() > 0 {
            decoded.rate()
        } else {
            self.rate
        };
        self.resampler = Some(Resampler {
            context: make_resampler(format, layout, rate, self.rate)?,
            in_format: format,
            in_layout_bits: layout_bits,
            in_channels: channels,
            in_rate: rate,
        });
        Ok(())
    }

    fn flush_resampler(
        &mut self,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        if let Some(resampler) = self.resampler.as_mut() {
            let mut output = frame::Audio::new(
                Sample::F32(format::sample::Type::Planar),
                8192,
                ChannelLayout::STEREO,
            );
            let _ = resampler.context.flush(&mut output);
            if output.samples() > 0 {
                self.append_output(&output, octx, timings)?;
            }
        }
        Ok(())
    }

    fn append_output(
        &mut self,
        output: &frame::Audio,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        let remaining = (self.limit - self.filled).max(0) as usize;
        let samples = output.samples().min(remaining);
        if samples == 0 {
            return Ok(());
        }
        self.buffer.append(output, samples);
        self.filled += samples as i64;
        self.drain(octx, timings)
    }

    fn drain(&mut self, octx: &mut format::context::Output, timings: &mut Timings) -> Result<()> {
        while self.buffer.left.len() >= self.buffer.frame_size {
            let frame_size = self.buffer.frame_size;
            let mut output = frame::Audio::new(
                Sample::F32(format::sample::Type::Planar),
                frame_size,
                ChannelLayout::STEREO,
            );
            output
                .plane_mut::<f32>(0)
                .copy_from_slice(&self.buffer.left[..frame_size]);
            output
                .plane_mut::<f32>(1)
                .copy_from_slice(&self.buffer.right[..frame_size]);
            self.buffer.left.drain(..frame_size);
            self.buffer.right.drain(..frame_size);

            output.set_pts(Some(self.next_pts));
            self.next_pts += frame_size as i64;
            let now = Instant::now();
            self.encoder
                .send_frame(&output)
                .context("submitting audio frame to encoder")?;
            timings.audio_send += now.elapsed();
            drain_audio_encoder(
                &mut self.encoder,
                octx,
                self.out_index,
                self.time_base,
                timings,
            )?;
        }
        Ok(())
    }

    /// Pad with silence so each clip's audio lasts exactly as long as its video.
    fn pad_to(
        &mut self,
        target: i64,
        octx: &mut format::context::Output,
        timings: &mut Timings,
    ) -> Result<()> {
        if self.filled < target {
            self.buffer.pad((target - self.filled) as usize);
            self.filled = target;
            self.drain(octx, timings)?;
        }
        Ok(())
    }

    fn finish(&mut self, octx: &mut format::context::Output, timings: &mut Timings) -> Result<()> {
        // AAC encoders need full frames; zero-pad the tail instead of silently
        // dropping up to one frame of samples.
        let pending = self.buffer.left.len();
        let frame_size = self.buffer.frame_size;
        if pending % frame_size != 0 {
            self.buffer.pad(frame_size - pending % frame_size);
            self.drain(octx, timings)?;
        }
        self.encoder.send_eof().ok();
        drain_audio_encoder(
            &mut self.encoder,
            octx,
            self.out_index,
            self.time_base,
            timings,
        )
    }
}

fn drain_audio_encoder(
    encoder: &mut ffmpeg::codec::encoder::audio::Encoder,
    octx: &mut format::context::Output,
    out_index: usize,
    encoder_time_base: Rational,
    timings: &mut Timings,
) -> Result<()> {
    let output_time_base = octx
        .stream(out_index)
        .map(|stream| stream.time_base())
        .unwrap_or(encoder_time_base);

    let mut packet = Packet::empty();
    loop {
        let now = Instant::now();
        let result = encoder.receive_packet(&mut packet);
        timings.audio_write += now.elapsed();
        match result {
            Ok(()) => {
                packet.set_stream(out_index);
                packet.rescale_ts(encoder_time_base, output_time_base);
                packet
                    .write_interleaved(octx)
                    .context("writing encoded audio packet")?;
            }
            Err(error) if error == ffmpeg::Error::Eof || is_again(error) => break,
            Err(error) => bail!("audio encoder failed: {error}"),
        }
    }
    Ok(())
}

fn normalize_layout(layout: ChannelLayout, channels: u16) -> (ChannelLayout, u64, u16) {
    let channels = if channels > 0 {
        channels
    } else if !layout.is_empty() && layout.channels() > 0 {
        layout.channels() as u16
    } else {
        2
    };
    let layout = if layout.is_empty() || layout.channels() <= 0 {
        ChannelLayout::default(channels as i32)
    } else {
        layout
    };
    let bits = layout.bits();
    let channels = layout.channels().max(0) as u16;
    (layout, bits, channels)
}

fn make_resampler(
    in_format: Sample,
    in_layout: ChannelLayout,
    in_rate: u32,
    out_rate: u32,
) -> Result<resampling::Context> {
    resampling::Context::get(
        in_format,
        in_layout,
        in_rate.max(1),
        Sample::F32(format::sample::Type::Planar),
        ChannelLayout::STEREO,
        out_rate,
    )
    .context("creating audio resampler")
}

fn audio_sample_limit(ictx: &format::context::Input, rate: u32) -> i64 {
    let duration = ictx.duration();
    if duration <= 0 {
        return i64::MAX / 4;
    }
    let seconds = duration as f64 / f64::from(ffi::AV_TIME_BASE);
    (seconds * rate as f64).round() as i64
}

fn samples_for_frames(frames: i64, fps: Rational, rate: u32) -> i64 {
    if fps.numerator() <= 0 || frames <= 0 {
        return 0;
    }
    let value = frames as i128 * fps.denominator() as i128 * rate as i128;
    let denominator = fps.numerator() as i128;
    ((value + denominator / 2) / denominator) as i64
}

fn is_again(error: ffmpeg::Error) -> bool {
    error
        == ffmpeg::Error::Other {
            errno: ffmpeg::error::EAGAIN,
        }
}

fn rescale(ticks: i64, from: Rational, to: Rational) -> i64 {
    if from.numerator() == 0
        || from.denominator() == 0
        || to.numerator() == 0
        || to.denominator() == 0
    {
        return ticks;
    }
    unsafe { ffi::av_rescale_q(ticks, from.into(), to.into()) }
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
    output_color: ColorInfo,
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

    // A fixed canvas is square-pixel; otherwise keep the source aspect so
    // anamorphic footage still displays correctly.
    let aspect = if opts.width.is_some() || opts.height.is_some() {
        Rational::new(1, 1)
    } else {
        let aspect = decoder.aspect_ratio();
        if aspect.numerator() > 0 && aspect.denominator() > 0 {
            aspect
        } else {
            Rational::new(1, 1)
        }
    };
    video.set_aspect_ratio(aspect);

    video.set_colorspace(output_color.space);
    // The pipeline converts full-range input to limited range, so the encoded
    // stream is always plain yuv420p, never the yuvj420p alias.
    video.set_color_range(output_color.range);
    video.set_color_primaries(output_color.primaries);
    video.set_color_transfer_characteristic(output_color.transfer);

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
    let seconds = duration as f64 / f64::from(ffi::AV_TIME_BASE);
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
    Ok(output.with_file_name(format!(
        ".{stem}.{}.partial.{extension}",
        std::process::id()
    )))
}

/// Embedded so the binary stays self contained; override with `--font`.
const DEFAULT_FONT: &[u8] = include_bytes!("../fonts/B612Mono-Regular.ttf");

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    #[test]
    fn portrait_is_pillarboxed_in_a_landscape_canvas() {
        let canvas = size(1920, 1080);
        let rect = fit(1080.0 / 1920.0, canvas);
        assert_eq!(
            rect,
            Rect {
                x: 656,
                y: 0,
                width: 608,
                height: 1080
            }
        );
    }

    #[test]
    fn landscape_fills_a_landscape_canvas() {
        let canvas = size(1920, 1080);
        let rect = fit(16.0 / 9.0, canvas);
        assert_eq!(
            rect,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn rects_stay_even_for_chroma() {
        let canvas = size(1920, 1080);
        for aspect in [9.0 / 16.0, 4.0 / 3.0, 16.0 / 9.0, 1.0] {
            let rect = fit(aspect, canvas);
            assert_eq!(rect.width % 2, 0);
            assert_eq!(rect.height % 2, 0);
            assert_eq!(rect.x % 2, 0);
            assert_eq!(rect.y % 2, 0);
        }
    }

    #[test]
    fn canvas_follows_the_source_when_not_configured() {
        assert_eq!(
            resolve_canvas(1080, 1920, None, None).unwrap(),
            size(1080, 1920)
        );
        assert_eq!(
            resolve_canvas(1080, 1920, Some(1920), None).unwrap(),
            size(1920, 3414)
        );
        assert_eq!(
            resolve_canvas(1080, 1920, None, Some(1080)).unwrap(),
            size(608, 1080)
        );
    }

    fn clock() -> FrameClock {
        // 1/30000 time base at 29.97 fps in and out.
        FrameClock::new(
            Rational::new(1, 30000),
            Rational::new(30000, 1001),
            Rational::new(1001, 30000),
        )
    }

    #[test]
    fn timestamps_map_onto_output_slots() {
        let mut clock = clock();
        // First frame anchors at zero.
        assert_eq!(clock.target(Some(30000)), 0);
        clock.next_pts = 1;
        assert_eq!(clock.target(Some(31001)), 1);
        clock.next_pts = 2;
        assert_eq!(clock.target(Some(32002)), 2);
    }

    #[test]
    fn duplicate_timestamps_are_dropped() {
        let mut clock = clock();
        assert_eq!(clock.target(Some(0)), 0);
        clock.next_pts = 1;
        assert_eq!(clock.target(Some(0)), 0);
        clock.next_pts = 1;
    }

    #[test]
    fn missing_timestamps_use_the_source_rate() {
        let mut clock = clock();
        assert_eq!(clock.target(None), 0);
        clock.next_pts = 1;
        assert_eq!(clock.target(None), 1);
    }

    #[test]
    fn sample_targets_follow_the_frame_rate() {
        assert_eq!(samples_for_frames(30, Rational::new(30, 1), 48_000), 48_000);
        assert_eq!(
            samples_for_frames(30000, Rational::new(30000, 1001), 48_000),
            48_048_000
        );
    }
}
