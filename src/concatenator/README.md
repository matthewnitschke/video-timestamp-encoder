# video-concat

Concatenates MP4 clips into one sequence with the same rules a video editor
uses: a single project canvas, aspect-ratio-preserving fit, black bars instead
of cropping, and audio continued across every clip.

Like `rust-overlay`, this is a standalone Rust binary linked directly against
`libav*` — no `ffmpeg` subprocess and no intermediate files.

## Build

Requires Rust 1.85+ and FFmpeg development libraries discoverable by
`pkg-config` (same requirements as `rust-overlay`).

```sh
cargo build --release
# target/release/video-concat
```

A `rust-toolchain.toml` pins stable, since `ffmpeg-next` uses edition 2024.

## Usage

```sh
# Concatenate clips; default output is <first-stem>.concatenated.mp4
video-concat a.mp4 b.mp4 c.mp4

# Explicit output, optional project settings
video-concat -o trip.mp4 --width 1920 --height 1080 --fps 30000/1001 \
  clip1.mp4 clip2.mp4

# Force a full re-encode / inspect where the time goes
video-concat --no-remux --benchmark -y -o out.mp4 a.mp4 b.mp4

# Add one chapter per day (filenames must contain YYYY-MM-DD)
video-concat --chapters -o out.mp4 2025-06-12_*.mp4 2025-03-15_*.mp4
```

Every positional argument is an input. There is no positional output argument,
so even an output named `*.mp4` cannot be mistaken for a clip.

## How clips are fitted

- **Canvas:** the largest clip sets the project resolution and orientation,
  regardless of input order. Landscape wins a resolution tie, so a mixed set
  containing 1080x1920 and 1920x1080 clips renders as 1920x1080. `--width` or
  `--height` still overrides the size while preserving the project aspect.
- **Fit:** each clip is scaled to fit inside the canvas, centred, with black
  bars. Nothing is cropped. The canvas is cleared at every clip boundary, so
  bars never retain pixels from the previous clip. Offsets and scaled
  dimensions are rounded to even pixels for 4:2:0 chroma. Scaling uses Lanczos
  with accurate rounding.
- **Colour:** the project inherits the reference clip's colour space, range,
  primaries and transfer (including BT.2020/HLG phone footage), and swscale
  converts other clips into it. SDR clips are never retagged as a different
  matrix.
- **Rotation:** phone display matrices are applied before fitting; the output
  has no rotation metadata.
- **Frame rate:** the first clip's rate is used by default. Frames are
  duplicated or dropped per clip so every clip plays at its original speed.
- **Audio:** all audio is decoded, resampled to 48 kHz stereo and encoded once
  as AAC. Missing audio becomes silence instead of shifting later clips.
- **Metadata:** deliberately not copied, so stale rotation/duration tags from
  one clip cannot affect the whole timeline.

## Day chapters

`--chapters` is opt-in. It reads `YYYY-MM-DD` from each input filename and adds
one MP4 chapter per consecutive run of clips from the same day, titled `Jun
12th`, `Mar 15th`, and so on. Inputs should be supplied in playback order; a
day that reappears later gets another marker rather than a chapter that spans
unrelated clips. If a filename has no valid date, or a clip has no duration,
the run fails instead of silently producing a wrong timeline. Both the remux
and re-encode paths support chapters.

## Speed

Two paths, chosen automatically:

1. **Stream copy (default when safe).** If every clip has identical H.264 /
   AAC parameters, time bases, frame rate and no rotation, clips are joined by
   the concat demuxer and remuxed without decoding or encoding. This is
   typically 100×+ faster and lossless. `--no-remux` disables it.
2. **Single encode pass.** Otherwise one decoder feeds one encoder; there is
   no per-clip intermediate file. The canvas frame is reused, swscale contexts
   are cached per clip, and decoding uses frame threading. CRF 16 plus Lanczos
   keeps re-encoded clips close to their source quality; `--crf 14` is a good
   near-transparent choice if file size is not a concern. With Lanczos scaling,
   scale and encode are roughly half of runtime each; `-preset` and `-e` are
   still the main speed levers:

   ```sh
   video-concat -e libx264 --preset ultrafast --crf 20 -o fast.mp4 *.mp4
   video-concat -e videotoolbox --bpp 0.2 -o fast.mp4 *.mp4  # macOS
   ```

`--benchmark` reports decode, scale, audio and encode time separately. In the
re-encode path, the scale + canvas copy is usually a few percent of runtime;
the rest is decode and encode.

## Options

| Flag | Default | Description |
| --- | --- | --- |
| `-o, --output <PATH>` | `<first stem>.concatenated.mp4` | Destination path |
| `--width <PX>` / `--height <PX>` | from clips | Override canvas size; the other dimension follows the first clip's aspect |
| `-r, --fps <RATE>` | first clip | Output frame rate (`30`, `29.97`, `30000/1001`) |
| `--no-audio` | off | Drop audio instead of concatenating it |
| `--no-remux` | off | Force the full re-encode path |
| `--chapters` | off | Add one chapter per day from `YYYY-MM-DD` filenames |
| `-e, --encoder <NAME>` | `auto` | `auto` (= `libx264`, hardware fallback), `videotoolbox`, `nvenc`, `qsv`, or any ffmpeg encoder |
| `--crf <F>` | `16` | Quality for software encoders |
| `--preset <NAME>` | `veryfast` | x264 preset |
| `--bitrate <RATE>` | derived | Hardware/video bitrate, e.g. `12M`, `8000k` |
| `--bpp <F>` | `0.20` | Bits per pixel for the derived bitrate |
| `--threads <N>` | `0` | Decoder threads; `0` lets ffmpeg choose |
| `-y, --overwrite` | off | Replace an existing output |
| `-q, --quiet` | off | Suppress progress output |
| `--benchmark` | off | Print per-stage timings |

## Failure safety and limitations

- Output is written to `.<name>.<pid>.partial.mp4` and renamed only after a
  successful trailer; failures leave existing files untouched.
- The stream-copy path requires uniform streams. Any difference in codec,
  resolution, SAR, rotation, frame rate, time base or audio layout falls back
  to re-encoding.
- Output is always H.264 (`yuv420p`) plus AAC in an MP4 container.
- Non-video, non-audio streams (subtitles, data) are not carried over.
- Extremely large canvases inherit the memory bandwidth cost of scaling and
  encoding at that resolution.

## Layout

```
src/main.rs       CLI, probing, and reporting
src/cli.rs        dependency-free argument parsing
src/probe.rs      stream inspection (no decoding)
src/canvas.rs     project size and aspect-ratio fit
src/remux.rs      zero-transcode concat-demuxer fast path
src/concat.rs     decode -> scale/pad -> encode/mux pipeline
src/rotate.rs     display-matrix autorotation
src/paths.rs      atomic-output helpers
```
