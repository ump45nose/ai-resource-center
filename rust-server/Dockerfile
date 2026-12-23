# syntax=docker/dockerfile:1
# Build from repository root:
#   docker build -f rust-server/Dockerfile -t ai-resource-center:rust-server-v2 .

FROM node:24-bookworm-slim AS web-build
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY index.html tsconfig.json vite.config.ts ./
COPY public ./public
COPY web ./web
RUN npm run build

FROM rust:1-bookworm AS rust-build
WORKDIR /build
COPY docs/openapi.json ./docs/openapi.json
COPY rust-server/Cargo.toml ./rust-server/Cargo.toml
COPY rust-server/Cargo.lock* ./rust-server/
COPY rust-server/src ./rust-server/src
WORKDIR /build/rust-server
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/rust-server/target \
    (cargo build --release --locked || cargo build --release) \
    && cp target/release/ai-resource-center-server /usr/local/bin/ai-resource-center-server

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=web-build /app/dist /app/dist
COPY --from=rust-build /usr/local/bin/ai-resource-center-server /usr/local/bin/ai-resource-center-server
ENV DATA_DIR=/data \
    DIST_DIR=/app/dist \
    HOST=0.0.0.0 \
    PORT=18323 \
    MALLOC_ARENA_MAX=2
EXPOSE 18323
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/ai-resource-center-server", "--healthcheck"]
CMD ["/usr/local/bin/ai-resource-center-server"]
