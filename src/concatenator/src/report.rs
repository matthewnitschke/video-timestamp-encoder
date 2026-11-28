use std::time::Duration;

use ffmpeg::Rational;

#[derive(Clone, Debug)]
pub struct Report {
    pub frames: u64,
    pub chapters: usize,
    pub elapsed: Duration,
    pub decode: Duration,
    pub scale: Duration,
    pub audio: Duration,
    pub encode: Duration,
    pub remux: bool,
    pub width: u32,
    pub height: u32,
    pub fps: Rational,
    pub encoder: &'static str,
    pub output_bytes: u64,
}
