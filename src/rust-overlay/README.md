# video-date-overlay

Burns a `MM/DD/YYYY` date into the top-left corner of a video, sized relative to
the frame so it looks identical at 720p, 1080p, 4K, and beyond.

This is a standalone Rust replacement for the `ffmpeg -vf drawtext` pass. It
links `libav*` directly and does the overlay on decoded YUV planes:

- The date is rasterized **once** into an anti-aliased coverage mask.
- Each frame only touches the glyph rectangle, with a precomputed
  `alpha × value` lookup instead of per-pixel math or RGB conversion.
- Audio, subtitles, and other non-video streams are **copied**, never re-encoded.
- Decoding is frame-threaded (the `libavcodec` default is a single thread, which
  is ~5× slower), and the default encoder is `libx264 -preset veryfast`.
- `h264_videotoolbox` (macOS), `h264_nvenc` and `h264_qsv` (Linux/Windows) are
  still available with `-e videotoolbox|nvenc|qsv`; `auto` falls back to them
  when `libx264` is not built in.

The overlay itself costs roughly **0.02–0.11 ms per frame**; overall speed is
dominated by decode + encode, exactly like a plain remux/re-encode.

## Build

Requires Rust 1.85+ and FFmpeg development libraries discoverable by
`pkg-config`.

```sh
# macOS
brew install ffmpeg

# Debian/Ubuntu
sudo apt install clang libavcodec-dev libavformat-dev libavutil-dev \
  libswscale-dev libavfilter-dev pkg-config

cargo build --release
```

The binary is `target/release/video-date-overlay` and embeds the font, so it can
be copied anywhere.

## Usage

```sh
# Date inferred from a filename like 2025-01-21_19-50-09.mp4
video-date-overlay 2025-01-21_19-50-09.mp4
# -> 2025-01-21_19-50-09.overlaid.mp4

# Explicit date and output
video-date-overlay --date 01/21/2025 input.mp4 output.mp4

# Replace the file in place (written to a temp file, then atomically renamed)
video-date-overlay --in-place --date 01/21/2025 input.mp4

# Measure where time goes
video-date-overlay --benchmark --date 01/21/2025 input.mp4 output.mp4
```

Position and size match the previous `drawtext` filter exactly:

```
x = w / margin_divisor, y = h / margin_divisor
fontsize = sqrt(w*w + h*h) / font_size_divisor
```

with defaults `margin_divisor = 48` and `font_size_divisor = 42`, so text
scales with the frame diagonal instead of being a fixed pixel size.

### Options

| Flag | Default | Description |
| --- | --- | --- |
| `-d, --date <DATE>` | filename | `MM/DD/YYYY`, `YYYY-MM-DD`, or `YYYYMMDD` |
| `-o, --output <PATH>` | `<stem>.overlaid.<ext>` | Output path |
| `--in-place` | off | Atomically replace the input |
| `-y, --overwrite` | off | Overwrite an existing output |
| `--font <PATH>` | embedded B612 Mono | TTF/OTF font |
| `--font-size-divisor <F>` | `42` | Larger = smaller text |
| `--margin-divisor <F>` | `48` | Larger = tighter margin |
| `--color <white\|black>` | `white` | Overlay color |
| `-e, --encoder <NAME>` | `auto` | `auto` (= `libx264`, hardware fallback), `videotoolbox`, `nvenc`, `qsv`, or any ffmpeg encoder |
| `--crf <F>` | `18` | Quality for software encoders |
| `--preset <NAME>` | `veryfast` | x264 preset |
| `--bitrate <RATE>` | derived | Hardware bitrate, e.g. `12M`, `8000k` |
| `--bpp <F>` | `0.20` | Bits per pixel for the derived hardware bitrate |
| `--threads <N>` | `0` | Decoder threads; `0` lets ffmpeg pick one per core |
| `--encoder-threads <N>` | `0` | x264 threads; `0` lets x264 pick one per core |
| `--no-metadata` | off | Do not copy metadata, do not tag `burned=1` |
| `-q, --quiet` | off | Suppress progress output |
| `--benchmark` | off | Per-stage timings |

## Details

- **Pixel formats:** output is 8-bit 4:2:0 H.264. Inputs are converted with
  `swscale` when needed (4:2:2, 4:4:4, 10-bit, RGB, …). `yuvj420p` is handled
  without a conversion pass.
- **Rotation:** phone videos with a display matrix are turned upright before
  the overlay (like ffmpeg's autorotate), so the date is in the top-left of the
  displayed video. `--benchmark` reports the display resolution.
- **Full range:** `yuvj*` input is tagged full range and the overlay uses 255
  instead of 235 for white.
- **Timestamps:** output frames are re-timestamped on a clean `1/fps` grid;
  copied streams are rescaled to the muxer's time base.
- **Failure safety:** output is written to `.<name>.<pid>.partial.<ext>` and
  renamed only after a successful trailer, so a crash never leaves a truncated
  file.

### Limitations

- Video must be re-encoded; burnt-in text cannot be added without decoding and
  re-encoding.
- Copied subtitle streams must be supported by the output container.
- Rotation of odd-sized frames is rejected (4:2:0 requires even dimensions).
- Hardware encoders on macOS take a target bitrate rather than a quality value,
  so `--crf`/`--preset` only apply to `libx264`. Use `--bpp` or `--bitrate` to
  trade size for quality.

## Benchmarks

`scripts/benchmark.sh` compares this tool with the `drawtext` pipeline (or a
plain re-encode when the local ffmpeg build lacks `drawtext`):

```sh
./scripts/benchmark.sh 2025-01-21_10-00-00.mp4 3
ENCODERS="auto videotoolbox" CRF=18 PRESET=veryfast ./scripts/benchmark.sh clip.mp4 3
```

Measured on an Apple M1 Max, ffmpeg 8.1.2 (Homebrew build without `drawtext`),
`libx264 -crf 18 -preset veryfast` baseline:

| Clip | ffmpeg re-encode | this tool (`auto`, x264 veryfast) | this tool (`videotoolbox`) |
| --- | --- | --- | --- |
| 1080p30, 20 s | 1.41 s | 1.04 s | 1.92 s |
| 4K30, 10 s | 2.33 s | 1.80 s | 3.40 s |

The ffmpeg baseline has no overlay at all, so the comparison is conservative:
the `drawtext` build would be slower. In the 1080p run the overlay pass costs
about 25 ms for 600 frames (~0.04 ms/frame), i.e. under 3% of runtime.
Software x264 `veryfast` beats VideoToolbox on wall clock here (2× at 1080p,
1.9× at 4K) and produces smaller files; VideoToolbox is the lower-CPU choice
(1.6 s vs 8 s of CPU time for the 1080p clip).

## Layout

```
src/main.rs       CLI entry point and reporting
src/cli.rs        dependency-free argument parsing
src/date.rs       date parsing, filename inference, formatting
src/mask.rs       fontdue -> anti-aliased mask -> chroma mask
src/overlay.rs    alpha blend into Y/U/V planes
src/rotate.rs     display-matrix autorotation
src/transcode.rs  decode -> overlay -> encode, stream copy, muxing
fonts/            embedded B612 Mono
scripts/          benchmark harness
```
