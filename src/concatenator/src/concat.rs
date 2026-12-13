//! Decode -> fit to canvas -> encode pipeline for clips that cannot be remuxed.
//!
//! Each clip is decoded once, scaled/padded into a shared canvas frame, and fed
//! to a single encoder. Audio is resampled to one format and encoded once too,
//! so there is exactly one video and one audio stream in the final file.

use std::fs;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use ffmpeg::codec::context::Context as CodecContext;
use ffmpeg::codec::encoder::video::Encoder as VideoEncoder;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::software::resampling;
use ffmpeg::software::scaling;
use ffmpeg::{
    codec, color, encoder, ffi, format, frame, media, ChannelLayout, Codec, Dictionary, Packet,
    Rational,
};

use crate::canvas::{self, Rect, Size};
use crate::chapters::{self, DayChapter};
use crate::cli::{EncoderChoice, Options};
use crate::paths::{header_options, set_metadata, temp_output, TempPath};
use crate::probe::{ColorInfo, InputInfo, VideoInfo};
use crate::report::Report;
use crate::rotate::Rotation;
use crate::remux;

const AUDIO_RATE: u32 = 48_000;
const AUDIO_BITRATE: u64 = 192_000;

#[derive(Default)]
pub struct Timings {
    pub decode: Duration,
    pub scale: Duration,
    pub audio: Duration,
    pub send: Duration,
    pub receive: Duration,
    pub write: Duration,
    pub audio_send: Duration,
    pub audio_write: Duration,
}

pub fn run(opts: &Options, infos: &[InputInfo]) -> Result<Report> {
    if !opts.overwrite && opts.output.exists() {
        bail!(
            "{} already exists (pass --overwrite to replace it)",
            opts.output.display()
        );
    }

    let chapters = if opts.chapters {
        chapters::build(infos)?
    } else {
        Vec::new()
    };

    if remux::can_remux(infos, opts) {
        return remux::run(infos, opts, &chapters);
    }

    encode(opts, infos, &chapters)
}

fn encode(opts: &Options, infos: &[InputInfo], chapters: &[DayChapter]) -> Result<Report> {
    let started = Instant::now();

    let fps = match opts.fps {
        Some((numerator, denominator)) => Rational::new(numerator as i32, denominator as i32),
        None => infos[0].video.fps,
    };
    let time_base = Rational::new(fps.denominator(), fps.numerator());
    let reference = canvas::choose_reference(infos);
    let canvas = canvas::choose_canvas(infos, opts.width, opts.height)?;
    let output_color = with_fallback(infos[reference].video.color, canvas.width, canvas.height);
    let temp = temp_output(&opts.output)?;

    let result = (|| -> Result<(State, u64)> {
        let mut state = build_output(
            opts,
            &temp,
            canvas,
            fps,
            time_base,
            output_color,
            chapters,
        )?;
        let mut frames = 0u64;
        for (index, info) in infos.iter().enumerate() {
            process_clip(info, &mut state, opts.threads)?;
            frames = state.next_video_pts as u64;
            if !opts.quiet {
                eprintln!(
                    "  [{}/{}] {} -> {} frames",
                    index + 1,
                    infos.len(),
                    info.path.file_name().unwrap_or_default().to_string_lossy(),
                    frames
                );
            }
        }
        state.video_encoder.send_eof().ok();
        drain_video(&mut state)?;
        finalize_audio(&mut state)?;
        if let Some(encoder) = state.audio_encoder.as_mut() {
            encoder.send_eof().ok();
        }
        drain_audio(&mut state)?;
        state.octx.write_trailer().context("writing output trailer")?;
        Ok((state, frames))
    })();

    let (state, frames) = match result {
        Ok(value) => value,
        Err(error) => {
            drop(temp);
            return Err(error);
        }
    };
    // Close the muxer before the temp file is renamed.
    drop(state.octx);

    let partial = temp.as_path().to_path_buf();
    fs::rename(&partial, &opts.output)
        .with_context(|| format!("moving output to {}", opts.output.display()))?;
    drop(temp);

    Ok(Report {
        frames,
        chapters: chapters.len(),
        elapsed: started.elapsed(),
        decode: state.timings.decode,
        scale: state.timings.scale,
        audio: state.timings.audio,
        encode: state.timings.send
            + state.timings.receive
            + state.timings.write
            + state.timings.audio_send
            + state.timings.audio_write,
        remux: false,
        width: canvas.width,
        height: canvas.height,
        fps,
        encoder: state.encoder_name,
        output_bytes: fs::metadata(&opts.output).map(|m| m.len()).unwrap_or(0),
    })
}

// ------------------------------------------------------------------- output

struct State {
    encoder_name: &'static str,
    octx: format::context::Output,
    video_encoder: VideoEncoder,
    audio_encoder: Option<ffmpeg::codec::encoder::audio::Encoder>,
    video_index: usize,
    audio_index: Option<usize>,
    time_base: Rational,
    audio_time_base: Rational,
    canvas: Size,
    output_color: ColorInfo,
    canvas_frame: frame::Video,
    next_video_pts: i64,
    next_audio_samples: i64,
    audio_filled: i64,
    audio_buffer: AudioBuffer,
    timings: Timings,
}

/// AAC encoders need exactly `frame_size` samples per frame, while resampled
/// chunks arrive in arbitrary sizes. Buffer them here and emit full frames.
struct AudioBuffer {
    left: Vec<f32>,
    right: Vec<f32>,
    frame_size: usize,
}

impl AudioBuffer {
    fn append(&mut self, frame: &frame::Audio, count: usize) {
        self.left
            .extend_from_slice(&frame.plane::<f32>(0)[..count]);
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

fn build_output(
    opts: &Options,
    temp: &TempPath,
    canvas: Size,
    fps: Rational,
    time_base: Rational,
    output_color: ColorInfo,
    chapters: &[DayChapter],
) -> Result<State> {
    let mut octx = format::output(temp.as_path())
        .with_context(|| format!("creating {}", temp.as_path().display()))?;

    let encoder_name = choose_encoder(&opts.encoder)?;
    let codec = encoder::find_by_name(encoder_name)
        .ok_or_else(|| anyhow!("encoder {encoder_name} is not available"))?;
    let video_encoder = build_video_encoder(
        codec,
        encoder_name,
        canvas,
        fps,
        time_base,
        output_color,
        opts,
    )?;
    let video_index;
    {
        let mut stream = octx.add_stream(codec).context("adding video stream")?;
        stream.set_time_base(time_base);
        stream.set_rate(fps);
        stream.set_avg_frame_rate(fps);
        stream.set_parameters(&video_encoder);
        video_index = stream.index();
    }

    let audio_time_base = Rational::new(1, AUDIO_RATE as i32);
    let (audio_encoder, audio_index) = if opts.audio {
        let audio_codec = encoder::find_by_name("aac")
            .ok_or_else(|| anyhow!("this ffmpeg build has no AAC encoder"))?;
        let mut audio_ctx = CodecContext::new_with_codec(audio_codec)
            .encoder()
            .audio()?;
        audio_ctx.set_rate(AUDIO_RATE as i32);
        audio_ctx.set_format(Sample::F32(format::sample::Type::Planar));
        audio_ctx.set_channel_layout(ChannelLayout::STEREO);
        audio_ctx.set_time_base(audio_time_base);
        audio_ctx.set_bit_rate(AUDIO_BITRATE as usize);
        let audio_encoder = audio_ctx
            .open_as_with(audio_codec, Dictionary::new())
            .context("opening AAC encoder")?;
        let index;
        {
            let mut stream = octx.add_stream(audio_codec).context("adding audio stream")?;
            stream.set_time_base(audio_time_base);
            stream.set_parameters(&audio_encoder);
            index = stream.index();
        }
        (Some(audio_encoder), Some(index))
    } else {
        (None, None)
    };

    let audio_frame_size = audio_encoder
        .as_ref()
        .map(|encoder| encoder.frame_size() as usize)
        .unwrap_or(1024)
        .max(1);

    chapters::write_chapters(&mut octx, chapters)?;
    set_metadata(&mut octx, &opts.metadata);
    octx.write_header_with(header_options(&opts.output, &opts.metadata))
        .context("writing output header")?;

    let mut canvas_frame = frame::Video::new(Pixel::YUV420P, canvas.width, canvas.height);
    clear_canvas(&mut canvas_frame, output_color)?;

    Ok(State {
        encoder_name,
        octx,
        video_encoder,
        audio_encoder,
        video_index,
        audio_index,
        time_base,
        audio_time_base,
        canvas,
        output_color,
        canvas_frame,
        next_video_pts: 0,
        next_audio_samples: 0,
        audio_filled: 0,
        audio_buffer: AudioBuffer {
            left: Vec::new(),
            right: Vec::new(),
            frame_size: audio_frame_size,
        },
        timings: Timings::default(),
    })
}

fn choose_encoder(choice: &EncoderChoice) -> Result<&'static str> {
    let available = |name: &str| encoder::find_by_name(name).is_some();
    let candidates: Vec<&'static str> = match choice {
        // x264 veryfast is faster than VideoToolbox on Apple silicon here.
        EncoderChoice::Auto => {
            let mut names = vec!["libx264"];
            #[cfg(target_os = "macos")]
            names.push("h264_videotoolbox");
            #[cfg(any(target_os = "linux", target_os = "windows"))]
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
        EncoderChoice::Named(name) => vec![Box::leak(name.clone().into_boxed_str())],
    };
    candidates
        .into_iter()
        .find(|name| available(name))
        .ok_or_else(|| anyhow!("no usable encoder found for {choice:?}"))
}

fn build_video_encoder(
    codec: Codec,
    name: &str,
    canvas: Size,
    fps: Rational,
    time_base: Rational,
    color_info: ColorInfo,
    opts: &Options,
) -> Result<VideoEncoder> {
    let mut video = CodecContext::new_with_codec(codec).encoder().video()?;
    video.set_width(canvas.width);
    video.set_height(canvas.height);
    video.set_format(Pixel::YUV420P);
    video.set_time_base(time_base);
    video.set_frame_rate(Some(fps));
    video.set_max_b_frames(0);
    video.set_gop(gop_size(fps));
    video.set_aspect_ratio(Rational::new(1, 1));
    video.set_colorspace(color_info.space);
    video.set_color_range(color_info.range);
    video.set_color_primaries(color_info.primaries);
    video.set_color_transfer_characteristic(color_info.transfer);

    let mut options = Dictionary::new();
    if name.starts_with("lib") {
        options.set("preset", &opts.preset);
        options.set("crf", &format!("{}", opts.crf));
    } else {
        let fps_value = fps.numerator() as f64 / fps.denominator() as f64;
        let bits = canvas.width as f64 * canvas.height as f64 * fps_value * opts.bpp;
        let bitrate = opts
            .bitrate
            .unwrap_or_else(|| (bits as u64).clamp(500_000, 200_000_000));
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

/// Fill in FFmpeg's "unspecified" tags with sane SDR defaults so the output is
/// not tagged BT.709 while still carrying BT.2020 pixels (or vice versa).
fn with_fallback(color_info: ColorInfo, width: u32, height: u32) -> ColorInfo {
    let hd = width >= 1280 || height >= 720;
    ColorInfo {
        space: if color_info.space == color::Space::Unspecified {
            if hd {
                color::Space::BT709
            } else {
                color::Space::BT470BG
            }
        } else {
            color_info.space
        },
        range: if color_info.range == color::Range::Unspecified {
            color::Range::MPEG
        } else {
            color_info.range
        },
        primaries: if color_info.primaries == color::Primaries::Unspecified {
            color::Primaries::BT709
        } else {
            color_info.primaries
        },
        transfer: if color_info.transfer == color::TransferCharacteristic::Unspecified {
            color::TransferCharacteristic::BT709
        } else {
            color_info.transfer
        },
    }
}

fn set_frame_color(frame: &mut frame::Video, color_info: ColorInfo) {
    frame.set_color_space(color_info.space);
    frame.set_color_range(color_info.range);
    frame.set_color_primaries(color_info.primaries);
    frame.set_color_transfer_characteristic(color_info.transfer);
}

/// Reset the reused canvas so letterbox/pillarbox bars never retain pixels
/// from the previous clip. Called once per clip, before its first frame.
fn clear_canvas(frame: &mut frame::Video, color_info: ColorInfo) -> Result<()> {
    unsafe {
        if ffi::av_frame_make_writable(frame.as_mut_ptr()) < 0 {
            bail!("could not make canvas frame writable");
        }
    }
    let black = if color_info.range == color::Range::JPEG {
        0
    } else {
        16
    };
    for plane in 0..3 {
        let length = frame.stride(plane) * frame.plane_height(plane) as usize;
        frame.data_mut(plane)[..length].fill(if plane == 0 { black } else { 128 });
    }
    set_frame_color(frame, color_info);
    Ok(())
}

/// Prefer per-frame metadata from the decoder, falling back to probe metadata.
fn source_color(
    frame: &frame::Video,
    probed: ColorInfo,
    width: u32,
    height: u32,
) -> ColorInfo {
    let mut probed = probed;
    if frame.format() == Pixel::YUVJ420P {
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

// -------------------------------------------------------------------- clips

fn process_clip(info: &InputInfo, state: &mut State, threads: usize) -> Result<()> {
    let mut ictx =
        format::input(&info.path).with_context(|| format!("opening {}", info.path.display()))?;
    let video_stream = ictx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("{} has no video stream", info.path.display()))?;
    let video_index = video_stream.index();

    let mut video_ctx = CodecContext::from_parameters(video_stream.parameters())
        .context("creating decoder")?;
    video_ctx.set_threading(codec::threading::Config {
        kind: codec::threading::Type::Frame,
        count: threads,
        ..Default::default()
    });
    let mut video_decoder = video_ctx.decoder().video().context("opening video decoder")?;

    let audio_stream = ictx.streams().best(media::Type::Audio);
    let audio_index = audio_stream.as_ref().map(|stream| stream.index());
    let mut audio_decoder = match audio_stream {
        Some(stream) if state.audio_encoder.is_some() => {
            let audio_ctx = CodecContext::from_parameters(stream.parameters())
                .context("creating audio decoder")?;
            Some(audio_ctx.decoder().audio().context("opening audio decoder")?)
        }
        _ => None,
    };

    let mut decoded_video = frame::Video::empty();
    clear_canvas(&mut state.canvas_frame, state.output_color)?;
    let mut clip_video = ClipVideo::new(
        &info.video,
        state.canvas,
        state.time_base,
        state.next_video_pts,
        state.output_color,
    )?;
    let mut clip_audio = audio_decoder
        .as_mut()
        .map(|decoder| ClipAudio::new(decoder))
        .transpose()?;
    let audio_start = state.audio_filled;
    let clip_samples = (info.duration * AUDIO_RATE as f64).round() as i64;
    let audio_end = audio_start + clip_samples.max(0);

    for (stream, packet) in ictx.packets() {
        if stream.index() == video_index {
            let now = Instant::now();
            let _ = video_decoder.send_packet(&packet);
            state.timings.decode += now.elapsed();
            loop {
                let now = Instant::now();
                if video_decoder.receive_frame(&mut decoded_video).is_err() {
                    state.timings.decode += now.elapsed();
                    break;
                }
                state.timings.decode += now.elapsed();
                clip_video.push(&mut decoded_video, state)?;
            }
        } else if Some(stream.index()) == audio_index {
            if let Some(decoder) = audio_decoder.as_mut() {
                let _ = decoder.send_packet(&packet);
                loop {
                    let mut decoded = frame::Audio::empty();
                    if decoder.receive_frame(&mut decoded).is_err() {
                        break;
                    }
                    if let Some(audio) = clip_audio.as_mut() {
                        audio.push(&decoded, state, audio_end)?;
                    }
                }
            }
        }
    }

    if video_decoder.send_eof().is_ok() {
        loop {
            let now = Instant::now();
            if video_decoder.receive_frame(&mut decoded_video).is_err() {
                state.timings.decode += now.elapsed();
                break;
            }
            state.timings.decode += now.elapsed();
            clip_video.push(&mut decoded_video, state)?;
        }
    }

    if let Some(decoder) = audio_decoder.as_mut() {
        decoder.send_eof().ok();
        loop {
            let mut decoded = frame::Audio::empty();
            if decoder.receive_frame(&mut decoded).is_err() {
                break;
            }
            if let Some(audio) = clip_audio.as_mut() {
                audio.push(&decoded, state, audio_end)?;
            }
        }
    }
    if let Some(audio) = clip_audio.as_mut() {
        audio.flush(state, audio_end)?;
    }

    // Keep the video timeline aligned with each clip's real duration, even if
    // the decoder produced slightly fewer frames than the container reports.
    if info.duration > 0.0 {
        let duration_pts = (info.duration
            * state.time_base.numerator() as f64
            / state.time_base.denominator() as f64)
            .round() as i64;
        state.next_video_pts = state
            .next_video_pts
            .max(clip_video.clip_start + duration_pts.max(1));
    }

    // Editors leave silence where a clip has no audio; keep later clips aligned.
    if clip_samples > 0 && state.audio_encoder.is_some() {
        let missing = audio_end - state.audio_filled;
        if missing > 0 {
            state.audio_buffer.pad(missing as usize);
            state.audio_filled += missing;
            drain_audio_buffer(state)?;
        }
    }

    Ok(())
}

// -------------------------------------------------------------------- video

struct ClipVideo {
    rotation: Rotation,
    rect: Rect,
    clip_start: i64,
    in_time_base: Rational,
    out_time_base: Rational,
    source_color: ColorInfo,
    output_color: ColorInfo,
    first_pts: Option<i64>,
    frame_number: i64,
    format_scaler: Option<scaling::Context>,
    format_key: Option<(ffmpeg::format::Pixel, u32, u32)>,
    fit_scaler: Option<scaling::Context>,
    fit_key: Option<(ffmpeg::format::Pixel, u32, u32)>,
    normalized: frame::Video,
    scaled: frame::Video,
}

impl ClipVideo {
    fn new(
        video: &VideoInfo,
        canvas: Size,
        out_time_base: Rational,
        clip_start: i64,
        output_color: ColorInfo,
    ) -> Result<Self> {
        let dar = video.display_width as f64 / video.display_height as f64;
        Ok(Self {
            rotation: video.rotation,
            rect: canvas::fit(dar, canvas),
            clip_start,
            in_time_base: video.time_base,
            out_time_base,
            source_color: video.color,
            output_color,
            first_pts: None,
            frame_number: 0,
            format_scaler: None,
            format_key: None,
            fit_scaler: None,
            fit_key: None,
            normalized: frame::Video::empty(),
            scaled: frame::Video::empty(),
        })
    }

    fn push(&mut self, decoded: &mut frame::Video, state: &mut State) -> Result<()> {
        let timestamp = decoded.timestamp().unwrap_or(self.frame_number);
        self.frame_number += 1;
        let first = *self.first_pts.get_or_insert(timestamp);
        let relative = rescale(timestamp - first, self.in_time_base, self.out_time_base);
        let target = self.clip_start + relative;

        // Duplicate frames when the source fps is lower, drop them when it is
        // higher — exactly what an editor's frame-rate conform does.
        while state.next_video_pts <= target {
            let pts = state.next_video_pts;
            state.next_video_pts += 1;
            self.render(decoded, &mut state.canvas_frame, &mut state.timings)?;
            state.canvas_frame.set_pts(Some(pts));
            state.canvas_frame.set_kind(ffmpeg::picture::Type::None);

            let now = Instant::now();
            state
                .video_encoder
                .send_frame(&state.canvas_frame)
                .context("submitting frame to encoder")?;
            state.timings.send += now.elapsed();
            drain_video(state)?;
        }
        Ok(())
    }

    fn render(
        &mut self,
        decoded: &mut frame::Video,
        canvas: &mut frame::Video,
        timings: &mut Timings,
    ) -> Result<()> {
        let source_format = decoded.format();
        let decoded_color = source_color(decoded, self.source_color, decoded.width(), decoded.height());
        let normalized = match source_format {
            Pixel::YUV420P | Pixel::YUVJ420P => decoded,
            _ => {
                let key = Some((source_format, decoded.width(), decoded.height()));
                if self.format_key != key {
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
                    self.format_scaler = Some(scaler);
                    self.format_key = key;
                }
                let now = Instant::now();
                self.format_scaler
                    .as_mut()
                    .unwrap()
                    .run(decoded, &mut self.normalized)
                    .context("converting frame to yuv420p")?;
                timings.scale += now.elapsed();
                &mut self.normalized
            }
        };

        let upright = self.rotation.apply(normalized)?;
        let work = upright.as_ref().unwrap_or(normalized);

        let key = Some((work.format(), work.width(), work.height()));
        if self.fit_key != key {
            let mut scaler = scaling::Context::get(
                work.format(),
                work.width(),
                work.height(),
                Pixel::YUV420P,
                self.rect.width,
                self.rect.height,
                scaling::Flags::LANCZOS | scaling::Flags::ACCURATE_RND,
            )
            .context("creating scaler")?;
            let work_color = source_color(work, self.source_color, work.width(), work.height());
            configure_scaler(&mut scaler, work_color, self.output_color)?;
            self.fit_scaler = Some(scaler);
            self.fit_key = key;
        }
        let now = Instant::now();
        self.fit_scaler
            .as_mut()
            .unwrap()
            .run(work, &mut self.scaled)
            .context("scaling frame to canvas")?;
        set_frame_color(&mut self.scaled, self.output_color);
        timings.scale += now.elapsed();

        unsafe {
            if ffi::av_frame_make_writable(canvas.as_mut_ptr()) < 0 {
                bail!("could not make canvas frame writable");
            }
        }
        for plane in 0..3 {
            let width = self.scaled.plane_width(plane) as usize;
            let height = self.scaled.plane_height(plane) as usize;
            let src_stride = self.scaled.stride(plane);
            let dst_stride = canvas.stride(plane);
            let divisor = if plane == 0 { 1 } else { 2 };
            let dst_x = (self.rect.x / divisor) as usize;
            let dst_y = (self.rect.y / divisor) as usize;
            let src = self.scaled.data(plane);
            let dst = canvas.data_mut(plane);
            for row in 0..height {
                let from = row * src_stride;
                let to = (dst_y + row) * dst_stride + dst_x;
                dst[to..to + width].copy_from_slice(&src[from..from + width]);
            }
        }
        Ok(())
    }
}

// -------------------------------------------------------------------- audio

struct ClipAudio {
    resampler: resampling::Context,
    in_format: Sample,
    in_layout_bits: u64,
    in_channels: u16,
    in_rate: u32,
}

impl ClipAudio {
    fn new(decoder: &ffmpeg::codec::decoder::Audio) -> Result<Self> {
        let (in_layout, in_layout_bits, in_channels) =
            normalize_layout(decoder.channel_layout(), decoder.channels());
        let in_format = decoder.format();
        let in_rate = if decoder.rate() > 0 {
            decoder.rate()
        } else {
            AUDIO_RATE
        };
        let resampler = make_resampler(in_format, in_layout, in_rate)?;
        Ok(Self {
            resampler,
            in_format,
            in_layout_bits,
            in_channels,
            in_rate,
        })
    }

    fn push(&mut self, decoded: &frame::Audio, state: &mut State, audio_end: i64) -> Result<()> {
        self.ensure_resampler(decoded, state, audio_end)?;

        let mut output = self.make_output(decoded.samples());
        let now = Instant::now();
        if self.resampler.run(decoded, &mut output).is_ok() {
            state.timings.audio += now.elapsed();
            return self.append_output(&output, state, audio_end);
        }

        // Some parameter changes are not detectable from frame metadata alone
        // (or ffmpeg reports them inconsistently). Recreate and retry.
        self.force_recreate_from_frame(decoded, state, audio_end)?;
        output = self.make_output(decoded.samples());
        let now = Instant::now();
        if self.resampler.run(decoded, &mut output).is_ok() {
            state.timings.audio += now.elapsed();
            return self.append_output(&output, state, audio_end);
        }

        // Last resort: ignore frame layout and derive from channels only.
        self.force_recreate_from_channels(decoded, state, audio_end)?;
        output = self.make_output(decoded.samples());
        let now = Instant::now();
        match self.resampler.run(decoded, &mut output) {
            Ok(_) => {
                state.timings.audio += now.elapsed();
                self.append_output(&output, state, audio_end)
            }
            Err(error) => {
                eprintln!(
                    "warning: dropping audio frame due to resample error ({error:?}); format={:?} rate={} channels={} layout_empty={} layout_bits={}",
                    decoded.format(),
                    decoded.rate(),
                    decoded.channels(),
                    decoded.channel_layout().is_empty(),
                    decoded.channel_layout().bits(),
                );
                // Drop this frame's audio; timeline padding at clip end keeps sync.
                Ok(())
            }
        }
    }

    fn flush(&mut self, state: &mut State, audio_end: i64) -> Result<()> {
        let mut output = frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            8192,
            ChannelLayout::STEREO,
        );
        let _ = self.resampler.flush(&mut output);
        if output.samples() > 0 {
            let _ = self.append_output(&output, state, audio_end);
        }
        Ok(())
    }

    fn make_output(&self, in_samples: usize) -> frame::Audio {
        let capacity = (in_samples as u64 * AUDIO_RATE as u64 / self.in_rate.max(1) as u64 + 512)
            as usize;
        frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            capacity.max(1),
            ChannelLayout::STEREO,
        )
    }

    fn ensure_resampler(
        &mut self,
        decoded: &frame::Audio,
        state: &mut State,
        audio_end: i64,
    ) -> Result<()> {
        let (layout, layout_bits, channels) =
            normalize_layout(decoded.channel_layout(), decoded.channels());
        let format = decoded.format();
        let rate = if decoded.rate() > 0 {
            decoded.rate()
        } else {
            self.in_rate
        };
        if format == self.in_format
            && layout_bits == self.in_layout_bits
            && channels == self.in_channels
            && rate == self.in_rate
        {
            return Ok(());
        }

        // The decoder changed audio parameters mid-stream. Flush the old
        // resampler before switching so buffered samples are not lost.
        let mut output = frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            8192,
            ChannelLayout::STEREO,
        );
        let _ = self.resampler.flush(&mut output);
        if output.samples() > 0 {
            let _ = self.append_output(&output, state, audio_end);
        }

        self.resampler = make_resampler(format, layout, rate)?;
        self.in_format = format;
        self.in_layout_bits = layout_bits;
        self.in_channels = channels;
        self.in_rate = rate;
        Ok(())
    }

    fn force_recreate_from_frame(
        &mut self,
        decoded: &frame::Audio,
        state: &mut State,
        audio_end: i64,
    ) -> Result<()> {
        // Best-effort flush of the old resampler; it may fail due to the same
        // input mismatch that triggered the retry.
        let mut output = frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            8192,
            ChannelLayout::STEREO,
        );
        let _ = self.resampler.flush(&mut output);
        if output.samples() > 0 {
            let _ = self.append_output(&output, state, audio_end);
        }

        let (layout, layout_bits, channels) =
            normalize_layout(decoded.channel_layout(), decoded.channels());
        let format = decoded.format();
        let rate = if decoded.rate() > 0 {
            decoded.rate()
        } else {
            self.in_rate
        };

        self.resampler = make_resampler(format, layout, rate)?;
        self.in_format = format;
        self.in_layout_bits = layout_bits;
        self.in_channels = channels;
        self.in_rate = rate;
        Ok(())
    }

    fn force_recreate_from_channels(
        &mut self,
        decoded: &frame::Audio,
        state: &mut State,
        audio_end: i64,
    ) -> Result<()> {
        let mut output = frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            8192,
            ChannelLayout::STEREO,
        );
        let _ = self.resampler.flush(&mut output);
        if output.samples() > 0 {
            let _ = self.append_output(&output, state, audio_end);
        }

        let channels = if decoded.channels() > 0 {
            decoded.channels()
        } else {
            self.in_channels.max(2)
        };
        let layout = ChannelLayout::default(channels as i32);
        let format = decoded.format();
        let rate = if decoded.rate() > 0 {
            decoded.rate()
        } else {
            self.in_rate
        };

        self.resampler = make_resampler(format, layout, rate)?;
        self.in_format = format;
        self.in_layout_bits = layout.bits();
        self.in_channels = layout.channels().max(0) as u16;
        self.in_rate = rate;
        Ok(())
    }

    fn append_output(
        &self,
        output: &frame::Audio,
        state: &mut State,
        audio_end: i64,
    ) -> Result<()> {
        let samples = output
            .samples()
            .min((audio_end - state.audio_filled).max(0) as usize);
        if samples == 0 {
            return Ok(());
        }
        state.audio_buffer.append(output, samples);
        state.audio_filled += samples as i64;
        drain_audio_buffer(state)
    }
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
) -> Result<resampling::Context> {
    resampling::Context::get(
        in_format,
        in_layout,
        in_rate.max(1),
        Sample::F32(format::sample::Type::Planar),
        ChannelLayout::STEREO,
        AUDIO_RATE,
    )
    .context("creating audio resampler")
}

fn drain_audio_buffer(state: &mut State) -> Result<()> {
    while state.audio_buffer.left.len() >= state.audio_buffer.frame_size {
        let frame_size = state.audio_buffer.frame_size;
        let mut output = frame::Audio::new(
            Sample::F32(format::sample::Type::Planar),
            frame_size,
            ChannelLayout::STEREO,
        );
        output.plane_mut::<f32>(0).copy_from_slice(&state.audio_buffer.left[..frame_size]);
        output.plane_mut::<f32>(1).copy_from_slice(&state.audio_buffer.right[..frame_size]);
        state.audio_buffer.left.drain(..frame_size);
        state.audio_buffer.right.drain(..frame_size);

        output.set_pts(Some(state.next_audio_samples));
        state.next_audio_samples += frame_size as i64;
        let now = Instant::now();
        state
            .audio_encoder
            .as_mut()
            .unwrap()
            .send_frame(&output)
            .context("submitting audio frame to encoder")?;
        state.timings.audio_send += now.elapsed();
        drain_audio(state)?;
    }
    Ok(())
}

fn finalize_audio(state: &mut State) -> Result<()> {
    if state.audio_encoder.is_none() {
        return Ok(());
    }
    let pending = state.audio_buffer.left.len();
    let frame_size = state.audio_buffer.frame_size;
    if pending % frame_size != 0 {
        state.audio_buffer.pad(frame_size - pending % frame_size);
    }
    drain_audio_buffer(state)
}

fn drain_video(state: &mut State) -> Result<()> {
    let output_time_base = state
        .octx
        .stream(state.video_index)
        .map(|stream| stream.time_base())
        .unwrap_or(state.time_base);
    let mut packet = Packet::empty();
    loop {
        let now = Instant::now();
        match state.video_encoder.receive_packet(&mut packet) {
            Ok(()) => {
                state.timings.receive += now.elapsed();
                packet.set_stream(state.video_index);
                packet.rescale_ts(state.time_base, output_time_base);
                let now = Instant::now();
                packet
                    .write_interleaved(&mut state.octx)
                    .context("writing encoded video packet")?;
                state.timings.write += now.elapsed();
            }
            Err(error) if error == ffmpeg::Error::Eof || is_again(error) => {
                state.timings.receive += now.elapsed();
                break;
            }
            Err(error) => bail!("video encoder failed: {error}"),
        }
    }
    Ok(())
}

fn drain_audio(state: &mut State) -> Result<()> {
    if state.audio_encoder.is_none() {
        return Ok(());
    }
    let output_time_base = state
        .octx
        .stream(state.audio_index.unwrap())
        .map(|stream| stream.time_base())
        .unwrap_or(state.audio_time_base);
    let mut packet = Packet::empty();
    loop {
        let now = Instant::now();
        match state
            .audio_encoder
            .as_mut()
            .unwrap()
            .receive_packet(&mut packet)
        {
            Ok(()) => {
                packet.set_stream(state.audio_index.unwrap());
                packet.rescale_ts(state.audio_time_base, output_time_base);
                packet
                    .write_interleaved(&mut state.octx)
                    .context("writing encoded audio packet")?;
                state.timings.audio_write += now.elapsed();
            }
            Err(error) if error == ffmpeg::Error::Eof || is_again(error) => {
                state.timings.audio_write += now.elapsed();
                break;
            }
            Err(error) => bail!("audio encoder failed: {error}"),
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

fn rescale(ticks: i64, from: Rational, to: Rational) -> i64 {
    if from.numerator() == 0 || from.denominator() == 0 || to.numerator() == 0 || to.denominator() == 0 {
        return ticks;
    }
    unsafe { ffi::av_rescale_q(ticks, from.into(), to.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_canvas_resets_luma_and_chroma() {
        let color_info = ColorInfo {
            space: color::Space::BT709,
            range: color::Range::MPEG,
            primaries: color::Primaries::BT709,
            transfer: color::TransferCharacteristic::BT709,
        };
        let mut canvas = frame::Video::new(Pixel::YUV420P, 16, 16);
        for plane in 0..3 {
            canvas.data_mut(plane).fill(200);
        }

        clear_canvas(&mut canvas, color_info).unwrap();

        for plane in 0..3 {
            let used = canvas.stride(plane) * canvas.plane_height(plane) as usize;
            let expected = if plane == 0 { 16 } else { 128 };
            assert!(canvas.data(plane)[..used].iter().all(|&value| value == expected));
        }
        assert_eq!(canvas.color_range(), color::Range::MPEG);
    }
}
