#!/bin/bash

mkdir -p testdata
BUILD_COMMIT="${BUILD_COMMIT:-$(git rev-parse --short HEAD 2>/dev/null || echo unknown)}"
docker build -q \
	--build-arg "BUILD_COMMIT=$BUILD_COMMIT" \
	--build-arg "BUILD_DATE=$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
	-t home-videos-server:dev .

ENTRY=src/index.tsx
[[ -f "$ENTRY" ]] || ENTRY=src/index.ts

docker run --rm -it --init \
	-p "${PORT:-3000}:3000" \
	--user "$(id -u):$(id -g)" \
	-e MEDIA_DIR=/media \
	-e "TZ=${TZ:-UTC}" \
	-e OVERLAY_ENCODER \
	-e OVERLAY_PRESET \
	-e OVERLAY_CRF \
	-e OVERLAY_BPP \
	-e OVERLAY_WIDTH \
	-e OVERLAY_HEIGHT \
	-e OVERLAY_FPS \
	-e OVERLAY_AUDIO_RATE \
	-e PARALLEL_JOBS \
	-v "$PWD/src:/app/src" \
	-v "$PWD/testdata:/media" \
	home-videos-server:dev pnpm tsx --watch "$ENTRY"
