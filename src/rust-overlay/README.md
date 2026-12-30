# video-date-overlay

Burns a `MM/DD/YYYY` date into the top-left corner of a video, sized relative to
the frame so it looks identical at 720p, 1080p, 4K, and beyond. Can also trim to
a `[start, end)` window and change container (e.g. `.mov` → `.mp4`) in the same
encode pass, or run with `--no-overlay` to trim/re-mux already-stamped clips.

Apart from the optional date overlay and trim window, the video is unchanged:
there is no letterboxing, frame-rate conversion, tone mapping, or color-space
conversion. Source resolution, SAR, pixel format, color tags, frame timing, and
non-video streams are preserved. The video encoder matches the source codec
family (HEVC → `libx265`, H.264 → `libx264`) with a visually lossless CRF.

- The date is rasterized **once** into an anti-aliased coverage mask.
- Each frame only touches the glyph rectangle, with a precomputed
  `alpha × value` lookup instead of per-pixel math or RGB conversion.
- 8-bit and 10/12-bit planar YUV are blended directly in their native sample
  depth and range (limited or full), so HDR HLG/BT.2020 and full-range JPEG
  clips keep their exact colors.
- Audio, subtitles, and other non-video streams are **copied**, never re-encoded.
- Decoding is frame-threaded (the `libavcodec` default is a single thread, which
  is ~5× slower).
- `h264_videotoolbox` (macOS), `h264_nvenc` and `h264_qsv` (Linux/Windows) are
  still available with `-e videotoolbox|nvenc|qsv`; `auto` falls back to them
  when `libx264`/`libx265` are not built in.

The overlay itself costs roughly **0.02–0.11 ms per frame**; overall speed is
dominated by decode + encode, exactly like a plain remux/re-encode.

## Build

Requires Rust 1.85+ and FFmpeg 6.1+ development libraries discoverable by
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

# Trim + convert .mov to .mp4 + burn the date in one pass (tags burned=1)
video-date-overlay --start 3.5 --end 12.0 -y 2025-01-21_19-50-09.mov 2025-01-21_19-50-09.mp4

# Trim an already-stamped clip in place without drawing the date again
video-date-overlay --no-overlay --start 1.0 --end 4.0 --in-place 2025-01-21_19-50-09.mp4

# Measure where time goes
video-date-overlay --benchmark --date 01/21/2025 input.mp4 output.mp4
```

Position and size follow the same formula as `ffmpeg`'s `drawtext`:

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
| `-e, --encoder <NAME>` | `auto` | `auto` (source codec family), `videotoolbox`, `nvenc`, `qsv`, or any ffmpeg encoder |
| `--crf <F>` | `18` | Quality for software encoders |
| `--preset <NAME>` | `superfast` | x264/x265 preset |
| `--threads <N>` | `0` | Decoder threads; `0` lets ffmpeg pick one per core |
| `--encoder-threads <N>` | `0` | Encoder threads; `0` lets the encoder pick one per core |
| `--start <SECONDS>` | `0` | Start of the kept segment (keyframe seek + exact frame decode cut) |
| `--end <SECONDS>` | EOF | End of the kept segment (exclusive) |
| `--no-overlay` | off | Do not draw the date (no `--date` or filename date needed) |
| `--no-metadata` | off | Do not copy metadata, do not tag `burned=1` |
| `-q, --quiet` | off | Suppress progress output |
| `--benchmark` | off | Per-stage timings |

## Details

- **Pixel formats:** planar 8-bit (`yuv420p`, `yuvj420p`, 4:2:2, 4:4:4) and
  10/12-bit little-endian YUV are overlaid and encoded in their native format.
  Only if the chosen encoder cannot accept the source format does `swscale`
  convert the pixel layout, using the same color matrix and range so colors are
  unchanged.
- **Rotation:** for phone videos with a display matrix, the text mask is rotated
  once into the stored orientation and the matrix is copied to the output, so
  the date is upright in the top-left of the displayed video without rotating
  any frames. Rotated input needs an MP4/MOV/M4V/MKV output.
- **Full range:** `yuvj*` input is tagged full range and the overlay uses 255
  instead of 235 for white (scaled to the source bit depth).
- **Timestamps:** source frame timestamps and stream time bases are passed
  through unchanged (shifted by `--start` so trimmed output starts near zero);
  copied streams are trimmed to the window and rescaled to the muxer's time base.
- **Failure safety:** output is written to `.<name>.<pid>.partial.<ext>` and
  renamed only after a successful trailer, so a crash never leaves a truncated
  file.

- **Preset:** at the same CRF, `superfast` measured equal or better SSIM/VMAF than
  `veryfast` for about 30% less CPU time, with files about 45% larger. Pass
  `--preset veryfast` to favor size over speed.

### Limitations

- Video must be re-encoded; burnt-in text cannot be added without decoding and
  re-encoding.
- Copied subtitle streams must be supported by the output container.
- Odd-sized frames are rejected (4:2:0 requires even dimensions).
- Hardware encoders on macOS only accept 8-bit 4:2:0, so 10-bit inputs fall
  back to a software encoder with `auto`.

## Benchmarks

`scripts/benchmark.sh` compares this tool with the `drawtext` pipeline (or a
plain re-encode when the local ffmpeg build lacks `drawtext`):

```sh
./scripts/benchmark.sh 2025-01-21_10-00-00.mp4 3
ENCODERS="auto" CRF=18 PRESET=superfast ./scripts/benchmark.sh clip.mp4 3
```

## Layout

```
src/main.rs       CLI entry point and reporting
src/cli.rs        dependency-free argument parsing
src/date.rs       date parsing, filename inference, formatting
src/mask.rs       fontdue -> anti-aliased mask -> chroma mask
src/overlay.rs    alpha blend into Y/U/V planes (8/10/12-bit)
src/rotate.rs     display-matrix handling (rotates the mask, not the frames)
src/transcode.rs  decode -> overlay -> encode, stream copy, muxing
fonts/            embedded B612 Mono
scripts/          benchmark harness
```
