#!/bin/bash

mkdir -p testdata
docker build -q -t home-videos-server:dev .

ENTRY=src/index.tsx
[[ -f "$ENTRY" ]] || ENTRY=src/index.ts

docker run --rm -it --init \
	-p "${PORT:-3000}:3000" \
	--user "$(id -u):$(id -g)" \
	-e MEDIA_DIR=/media \
	-e "TZ=${TZ:-UTC}" \
	-v "$PWD/src:/app/src" \
	-v "$PWD/testdata:/media" \
	home-videos-server:dev pnpm tsx --watch "$ENTRY"
