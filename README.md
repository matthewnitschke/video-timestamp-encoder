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
| `PARALLEL_JOBS` | `2` | concurrent conversion/overlay jobs; default `1` |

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
`parallelJobs`). Changes apply to future jobs; jobs
already running keep their current settings. Increasing `parallelJobs` scales
the worker pool up immediately.

## Stopping work

`POST /stop` (or the **Stop** button on the status page) aborts the active
conversion/overlay jobs, drops queued jobs, and removes partial `.in_progress`
and `.partial` files. The queue can be used again afterwards.
