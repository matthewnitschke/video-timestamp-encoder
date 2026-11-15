#!/usr/bin/env bash
#
# Compare this tool against the original `ffmpeg -vf drawtext` pipeline that it
# replaces. Both passes use the same font, placement and sizing formula.
#
#   ./scripts/benchmark.sh <video> [runs]
#
# Optional environment:
#   BIN        path to the release binary (default: target/release/video-date-overlay)
#   ENCODERS   space separated encoders to benchmark (default: "auto videotoolbox")
#   CRF        crf for software passes (default: 18)
#   PRESET     x264 preset (default: veryfast)
#   KEEP=1     keep generated outputs

set -euo pipefail

VIDEO=${1:?usage: benchmark.sh <video> [runs]}
RUNS=${2:-1}

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BIN=${BIN:-$ROOT/target/release/video-date-overlay}
FONT=${FONT:-$ROOT/fonts/B612Mono-Regular.ttf}
CRF=${CRF:-18}
PRESET=${PRESET:-veryfast}
ENCODERS=${ENCODERS:-"auto videotoolbox"}
KEEP=${KEEP:-0}

command -v ffmpeg >/dev/null || { echo "ffmpeg not found" >&2; exit 1; }
[[ -x $BIN ]] || { echo "missing binary at $BIN (cargo build --release)" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/video-date-bench.XXXXXX")
trap '[[ $KEEP == 1 ]] || rm -rf "$WORK"' EXIT

# The app derives the label from the filename; match that here.
BASE=$(basename "$VIDEO")
DATE_PART=${BASE%%_*}
IFS=- read -r YEAR MONTH DAY <<<"$DATE_PART"
LABEL=$(printf '%02d/%02d/%04d' "$((10#$MONTH))" "$((10#$DAY))" "$((10#$YEAR))")
TEXT_FILE="$WORK/label.txt"
printf '%s' "$LABEL" >"$TEXT_FILE"

median() {
  sort -n | awk '{a[NR]=$1} END { if (NR%2) print a[(NR+1)/2]; else print (a[NR/2]+a[NR/2+1])/2 }'
}

run_timed() {
  local out=$1
  shift
  local start end
  start=$(python3 -c 'import time;print(time.time())')
  "$@" >/dev/null 2>"$WORK/stderr.log" || {
    echo "command failed: $*" >&2
    cat "$WORK/stderr.log" >&2
    return 1
  }
  end=$(python3 -c 'import time;print(time.time())')
  python3 -c "print(f'{$end-$start:.3f}')"
}

describe() {
  ffprobe -v quiet -select_streams v:0 -show_entries stream=width,height,r_frame_rate,nb_frames \
    -of default=noprint_wrappers=1 "$VIDEO"
}

echo "input : $VIDEO"
echo "label : $LABEL"
describe | sed 's/^/        /'
echo

human() {
  awk -v b="$1" 'BEGIN { split("B KiB MiB GiB", u, " "); i=1; while (b>=1024 && i<4) { b/=1024; i++ } printf "%.1f%s", b, u[i] }'
}

has_drawtext=0
if ffmpeg -hide_banner -filters 2>/dev/null | awk '{print $2}' | grep -qx drawtext; then
  has_drawtext=1
fi

if [[ $has_drawtext == 1 ]]; then
  BASELINE_LABEL="ffmpeg drawtext"
  BASELINE_FILTER=(-vf "drawtext=fontfile=$FONT:textfile=$TEXT_FILE:x=w/48:y=h/48:fontsize=sqrt(w*w+h*h)/42:fontcolor=white")
else
  BASELINE_LABEL="ffmpeg (no drawtext)"
  BASELINE_FILTER=()
  echo "note: this ffmpeg build has no drawtext filter; baseline is a plain re-encode." >&2
  echo "      the real drawtext pass is strictly slower than this baseline." >&2
  echo
fi

printf '%-24s %10s %10s %12s\n' "pipeline" "run" "seconds" "size"
printf '%-24s %10s %10s %12s\n' "--------" "---" "-------" "----"

# ---------------------------------------------------------------- ffmpeg baseline
times=()
for ((i = 1; i <= RUNS; i++)); do
  out="$WORK/baseline-$i.mp4"
  t=$(run_timed "$out" ffmpeg -hide_banner -loglevel error -y -i "$VIDEO" \
    -map_metadata 0 -metadata "burned=1" -movflags use_metadata_tags \
    "${BASELINE_FILTER[@]}" \
    -c:v libx264 -crf "$CRF" -preset "$PRESET" -c:a copy "$out")
  size=$(stat -f%z "$out" 2>/dev/null || stat -c%s "$out")
  printf '%-24s %10d %10s %12s\n' "$BASELINE_LABEL" "$i" "$t" "$(human "$size")"
  times+=("$t")
done
printf '%-24s %10s %10s\n' "$BASELINE_LABEL (median)" "" "$(printf '%s\n' "${times[@]}" | median)"
echo

# ---------------------------------------------------------------- this tool
for encoder in $ENCODERS; do
  times=()
  for ((i = 1; i <= RUNS; i++)); do
    out="$WORK/rust-$encoder-$i.mp4"
    t=$(run_timed "$out" "$BIN" --encoder "$encoder" --crf "$CRF" --preset "$PRESET" \
      --overwrite --quiet "$VIDEO" "$out")
    size=$(stat -f%z "$out" 2>/dev/null || stat -c%s "$out")
    printf '%-24s %10d %10s %12s\n' "rust ($encoder)" "$i" "$t" "$(human "$size")"
    times+=("$t")
  done
  printf '%-24s %10s %10s\n' "rust ($encoder) (median)" "" "$(printf '%s\n' "${times[@]}" | median)"
  echo
done

if [[ $KEEP == 1 ]]; then
  echo "outputs kept in $WORK"
fi
