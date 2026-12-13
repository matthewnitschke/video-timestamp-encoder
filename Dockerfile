FROM node:26-slim AS overlay

# Build the Rust overlay against the exact same Debian/ffmpeg versions as the
# runtime image, so the binary links against libraries that exist there.
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    build-essential clang pkg-config curl ca-certificates \
    libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
    libavfilter-dev libavdevice-dev libswresample-dev \
  && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path

WORKDIR /build
COPY src/rust-overlay/Cargo.toml src/rust-overlay/Cargo.lock ./
# Compile dependencies once so source-only changes rebuild quickly.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY src/rust-overlay ./
# Docker preserves the host mtimes, which are older than the placeholder
# artifact, so touch the sources to force cargo to rebuild the real binary
# (dependency artifacts stay cached).
RUN find src fonts -type f -exec touch {} + \
  && cargo build --release \
  && ./target/release/video-date-overlay --version | grep -q video-date-overlay

WORKDIR /build-concat
COPY src/concatenator/Cargo.toml src/concatenator/Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY src/concatenator ./
RUN find src -type f -exec touch {} + \
  && cargo build --release \
  && ./target/release/video-concat --version | grep -q video-concat


FROM node:26-slim

RUN apt-get update \
  && apt-get install -y --no-install-recommends ffmpeg fonts-dejavu-core ca-certificates tzdata \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /app

RUN npm install -g pnpm@12.15.0

COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
# Keep the manifests world-readable: the container may run as an arbitrary
# --user uid, and pnpm reads pnpm-workspace.yaml even for `pnpm exec`/`pnpm tsx`.
RUN chmod 644 package.json pnpm-lock.yaml pnpm-workspace.yaml
# Dev image: `start-docker.sh` runs `pnpm tsx`, which lives in devDependencies.
RUN pnpm install --frozen-lockfile

COPY src ./src
COPY --from=overlay /build/target/release/video-date-overlay /app/bin/video-date-overlay
COPY --from=overlay /build-concat/target/release/video-concat /app/bin/video-concat
# src/ can be bind-mounted during development, so point at the image's binaries.
ENV RUST_OVERLAY=/app/bin/video-date-overlay
ENV VIDEO_CONCAT=/app/bin/video-concat

ENV NODE_ENV=production
ENV PORT=3000
# Mount the folder you want to list here: -v /path/to/videos:/media
ENV MEDIA_DIR=/media
ARG BUILD_COMMIT=unknown
ARG BUILD_DATE=
ENV BUILD_COMMIT=$BUILD_COMMIT
# Record provenance for the status page. start-docker.sh passes both, so the
# timestamp layer is rebuilt on every image build; a bare `docker build` still
# records the time this layer was last built.
RUN BUILD_DATE="${BUILD_DATE:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}" \
  && printf '{"commit":"%s","date":"%s"}\n' "$BUILD_COMMIT" "$BUILD_DATE" > /app/build-info.json

RUN mkdir -p /media && chown node:node /media

EXPOSE 3000
VOLUME ["/media"]

USER node

CMD ["node", "src/index.ts"]
