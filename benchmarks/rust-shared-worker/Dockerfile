FROM rust:1.89-bookworm@sha256:948f9b08a66e7fe01b03a98ef1c7568292e07ec2e4fe90d88c07bb14563c84ff AS builder
WORKDIR /src
COPY benchmarks/rust-shared-worker benchmarks/rust-shared-worker
COPY crates/agent/Cargo.toml crates/agent/
COPY crates/agent/src crates/agent/src
COPY crates/protocol/Cargo.toml crates/protocol/
COPY crates/protocol/src crates/protocol/src
RUN cargo build --locked --release --manifest-path benchmarks/rust-shared-worker/Cargo.toml

FROM debian:bookworm-slim@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 65532 --create-home worker
COPY --from=builder /src/benchmarks/rust-shared-worker/target/release/wasmagenthq-rust-shared-worker /usr/local/bin/wasmagenthq-rust-shared-worker
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/wasmagenthq-rust-shared-worker"]
