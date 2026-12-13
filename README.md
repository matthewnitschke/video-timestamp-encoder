# video-timestamp-encoder

A webservice for encoding dates onto the top lefthand corner of videos. Intended to stamp home videos with their dates they were recorded

```
pnpm install
pnpm dev
```

```
open http://localhost:3000
```

## Tuning CPU-only servers

The overlay re-encodes video with `libx264`, so on a machine without a GPU the
preset and thread counts are the main speed levers. These environment variables
set the initial defaults:

| Variable | Example | Meaning |
| --- | --- | --- |
| `OVERLAY_ENCODER` | `nvenc` | ffmpeg encoder name; default `auto` (`libx264`) |
| `OVERLAY_PRESET` | `superfast` | x264 preset; default `veryfast` |
| `OVERLAY_CRF` | `20` | x264 quality; default `18` |
| `OVERLAY_BPP` | `0.22` | bitrate estimate for hardware encoders |
| `OVERLAY_WIDTH` | `1280` | output canvas width; default `1920` |
| `OVERLAY_HEIGHT` | `720` | output canvas height; default `1080` |
| `OVERLAY_FPS` | `60` | output frame rate; default `30000/1001` |
| `OVERLAY_AUDIO_RATE` | `44100` | AAC stereo sample rate; default `48000` |
| `PARALLEL_JOBS` | `2` | concurrent conversion/overlay jobs; default `1` |

While it burns the date, the overlay normalizes every clip to one canvas
(`1920x1080` by default), one frame rate, and one audio format. Portrait clips
are pillarboxed with black bars. That makes each year's clips identical, so
`video-concat` can join them by stream copy instead of re-encoding the whole
year. Missing audio is filled with silence so every clip has the same streams.
Concatenation writes a single `<year>.mp4` per year, with a chapter marker at
the start of each clip.

For a CPU-only server, start with:

```sh
OVERLAY_PRESET=superfast OVERLAY_CRF=20 \
PARALLEL_JOBS=2 pnpm start
```

Keep `PARALLEL_JOBS` reasonable for the server's core count, and watch RAM:
4K encodes can use over 1 GiB each. `start-docker.sh` forwards all of these
environment variables into the container.

Overlay settings can also be changed at runtime from the status page, or with
`POST /settings` (JSON body with any of `encoder`, `preset`, `crf`, `bpp`,
`width`, `height`, `fps`, `audioRate`, `parallelJobs`). Changes apply to future
jobs; jobs already running keep their current settings. Increasing
`parallelJobs` scales the worker pool up immediately.

## Build provenance

The status page shows the git commit and the time the Docker image was built.
`start-docker.sh` passes `BUILD_COMMIT` (`git rev-parse --short HEAD`) and
`BUILD_DATE` (current UTC time) as build args, so those layers are rebuilt on
every run. A bare `docker build` still records the commit default (`unknown`)
and the time of that build. Running from source without a Docker build shows
`unknown`.

## Stopping work

`POST /stop` (or the **Stop** button on the status page) aborts the active
conversion/overlay jobs, drops queued jobs, and removes partial `.in_progress`
and `.partial` files. The queue can be used again afterwards.
