# Build context is the repository root (this is a Cargo workspace member),
# e.g.: podman build -f dashboard/Dockerfile -t dashboard .

FROM rust:1-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY Cargo.toml Cargo.lock VERSION ./
# Every workspace member must be present for cargo to load the workspace.
COPY sx127x sx127x
COPY lora-server lora-server
COPY roc-server roc-server
COPY dashboard dashboard
COPY monitor-rules monitor-rules
# No .git in the build context — the caller passes the version in (see
# roc-server/Dockerfile and dashboard/build.rs).
ARG GIT_SHA=unknown
ENV GIT_SHA=${GIT_SHA}
RUN cargo build --release -p dashboard

FROM debian:bookworm-slim
RUN useradd -r -U -M dashboard
COPY --from=builder /app/target/release/dashboard /usr/local/bin/dashboard

ENV DASHBOARD_LISTEN=0.0.0.0:8090
EXPOSE 8090
USER dashboard
ENTRYPOINT ["/usr/local/bin/dashboard"]
