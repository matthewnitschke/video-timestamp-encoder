#!/bin/bash

mkdir -p testdata
BUILD_COMMIT="${BUILD_COMMIT:-$(git rev-parse --short HEAD 2>/dev/null || echo unknown)}"
docker build -q \
	--build-arg "BUILD_COMMIT=$BUILD_COMMIT" \
	--build-arg "BUILD_DATE=$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
	-t home-videos-processor:dev .

ENTRY=src/index.tsx
[[ -f "$ENTRY" ]] || ENTRY=src/index.ts

run_tty=()
[[ -t 0 ]] && run_tty+=(-i)
[[ -t 1 ]] && run_tty+=(-t)

docker run --rm "${run_tty[@]}" --init \
	-p "${PORT:-3000}:3000" \
	--user "$(id -u):$(id -g)" \
	-e HOME=/tmp \
	-e MEDIA_DIR=/media \
	-e "TZ=${TZ:-UTC}" \
	-e PARALLEL_JOBS \
	-v "$PWD/src:/app/src" \
	-v "$PWD/testdata:/media" \
	home-videos-processor:dev pnpm tsx --watch "$ENTRY"
