//! Cheap metadata pass: open each file, inspect its streams, decode nothing.

use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use ffmpeg::codec::context::Context as CodecContext;
use ffmpeg::format::Pixel;
use ffmpeg::{codec, color, format, media, Rational};

use crate::rotate::Rotation;

#[derive(Clone, Debug)]
pub struct InputInfo {
    pub path: std::path::PathBuf,
    pub video: VideoInfo,
    pub audio: Option<AudioInfo>,
    /// Container duration in seconds, used for concat-demuxer offsets.
    pub duration: f64,
    pub stream_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorInfo {
    pub space: color::Space,
    pub range: color::Range,
    pub primaries: color::Primaries,
    pub transfer: color::TransferCharacteristic,
}

#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub codec_id: codec::Id,
    pub coded_width: u32,
    pub coded_height: u32,
    /// Upright, square-pixel dimensions (display matrix and SAR applied).
    pub display_width: u32,
    pub display_height: u32,
    pub pixel_format: Pixel,
    pub color: ColorInfo,
    pub rotation: Rotation,
    pub fps: Rational,
    pub time_base: Rational,
}

#[derive(Clone, Debug)]
pub struct AudioInfo {
    pub codec_id: codec::Id,
    pub rate: u32,
    pub channels: u16,
    pub format: ffmpeg::format::Sample,
    pub time_base: Rational,
}

pub fn probe(path: &Path) -> Result<InputInfo> {
    let context = format::input(path)
        .with_context(|| format!("opening {}", path.display()))?;

    let video_stream = context
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("{} has no video stream", path.display()))?;

    let decoder_ctx = CodecContext::from_parameters(video_stream.parameters())
        .context("creating video decoder context")?;
    let decoder = decoder_ctx
        .decoder()
        .video()
        .context("opening video decoder")?;

    let coded_width = decoder.width();
    let coded_height = decoder.height();
    if coded_width == 0 || coded_height == 0 {
        bail!("{} has unknown video dimensions", path.display());
    }

    let rotation = Rotation::from_stream(&video_stream);
    let sar = decoder.aspect_ratio();
    let sar = if sar.numerator() > 0 && sar.denominator() > 0 {
        sar
    } else {
        Rational::new(1, 1)
    };
    let (mut display_width, mut display_height) = if rotation.swapped() {
        (coded_height, coded_width)
    } else {
        (coded_width, coded_height)
    };
    // Canvas pixels are square; bake the sample aspect ratio into the size.
    let scale = sar.numerator() as f64 / sar.denominator() as f64;
    if scale > 1.0 {
        display_width = (display_width as f64 * scale).round() as u32;
    } else if scale < 1.0 {
        display_height = (display_height as f64 / scale).round() as u32;
    }
    if display_width < 2 || display_height < 2 {
        bail!("{} has invalid display dimensions", path.display());
    }

    let video = VideoInfo {
        codec_id: video_stream.parameters().id(),
        coded_width,
        coded_height,
        display_width,
        display_height,
        pixel_format: decoder.format(),
        color: ColorInfo {
            space: decoder.color_space(),
            range: decoder.color_range(),
            primaries: decoder.color_primaries(),
            transfer: decoder.color_transfer_characteristic(),
        },
        rotation,
        fps: pick_frame_rate(video_stream.avg_frame_rate(), video_stream.rate()),
        time_base: video_stream.time_base(),
    };

    let audio = match context.streams().best(media::Type::Audio) {
        Some(stream) => {
            let audio_ctx = CodecContext::from_parameters(stream.parameters())
                .context("creating audio decoder context")?;
            let audio_decoder = audio_ctx
                .decoder()
                .audio()
                .context("opening audio decoder")?;
            Some(AudioInfo {
                codec_id: stream.parameters().id(),
                rate: audio_decoder.rate(),
                channels: audio_decoder.channels(),
                format: audio_decoder.format(),
                time_base: stream.time_base(),
            })
        }
        None => None,
    };

    let duration = if context.duration() > 0 {
        context.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
    } else if video_stream.duration() > 0 && video.time_base.numerator() > 0 {
        video_stream.duration() as f64 * video.time_base.numerator() as f64
            / video.time_base.denominator() as f64
    } else {
        0.0
    };

    Ok(InputInfo {
        path: path.to_path_buf(),
        video,
        audio,
        duration,
        stream_count: context.streams().count(),
    })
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
