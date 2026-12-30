# Home Videos Processor

A webservice for encoding dates onto the top lefthand corner of videos. Intended to stamp home videos with their dates they were recorded

```
pnpm install
pnpm dev
```

```
open http://localhost:3000
```

## Workflow: Trim → Convert → Concatenate

1. **Trim** — pick a folder and mark what to change. Mark a kept range with two
   trim points (`T`, drag the timeline markers, or `←`/`→` to nudge the selected
   point by one frame) and/or mark whole files for deletion (`D` or **Delete**).
   Marks are saved automatically to `<folder>/.trim-state.json`; nothing touches
   the video files yet. The toolbar's **Total** shows the combined duration of
   all clips in the folder after pending delete and trim marks (clip durations
   are read directly from the `.mov`/`.mp4` `mvhd` header, with no `ffprobe`
   subprocess).
2. **Convert** — press **Process** on a folder. Convert handles every pending
   item for that folder through the job queue:
   - Files marked for deletion are deleted.
   - Marked trims are applied while converting the file to `.mp4` and burning
     the date overlay in **one encode pass** (no intermediate MP4 or separate
     trim re-encode). Already-burned clips that only need a trim keep their
     existing pixels (`--no-overlay`). Source files are deleted only after the
     new `.mp4` is fully written, and trim marks are cleared on success.
   - Unburned `.mov` files without trim marks are converted to `.mp4` and
     stamped in that same single pass, replacing the `.mov` once complete.

   **Stop** (or `POST /stop`) aborts in-flight encodes and drops queued jobs;
   partial outputs are removed and sources plus trim marks are left untouched
   so you can adjust marks and run Convert again. Concatenation (`Concatenate`)
   then merges the folder's `burned=1` `.mp4` files in filename order.

## Tuning CPU-only servers

The overlay re-encodes every video, so `PARALLEL_JOBS` is the main speed lever.
It sets how many conversion/overlay jobs run at once (default `1`):

| Variable | Example | Meaning |
| --- | --- | --- |
| `PARALLEL_JOBS` | `2` | concurrent conversion/overlay jobs; default `1` |

The overlay only burns `MM/DD/YYYY` into the upper-left corner. It keeps the
source resolution, aspect ratio, frame timing, pixel format, color tags, and
audio streams unchanged: no scaling, black bars, frame-rate conversion, or
color/tone mapping. Rotated phone clips are turned upright (a lossless pixel
rotation) so the date appears in the top-left of the displayed video.

For a CPU-only server, start with:

```sh
PARALLEL_JOBS=2 pnpm start
```

Keep it reasonable for the server's core count, and watch RAM: 4K encodes can
use over 1 GiB each. `start-docker.sh` forwards `PARALLEL_JOBS` into the
container.

`PARALLEL_JOBS` can also be changed at runtime from the status page, or with
`POST /settings` (JSON body `{"parallelJobs": 2}`). Changes apply to future
jobs; jobs already running keep their current settings. Increasing it scales
the worker pool up immediately.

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
