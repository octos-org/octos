# ============================================================
# Stage 1: Build the octos 3.0.0 binary (7-crate workspace)
# ============================================================
FROM rust:1.97-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        cmake \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Cache workspace dependency compilation
COPY Cargo.toml Cargo.lock ./
COPY crates/octos-llm/Cargo.toml crates/octos-llm/Cargo.toml
COPY crates/octos-kernel/Cargo.toml crates/octos-kernel/Cargo.toml
COPY crates/octos-harness/Cargo.toml crates/octos-harness/Cargo.toml
COPY crates/octos-ui-protocol/Cargo.toml crates/octos-ui-protocol/Cargo.toml
COPY crates/octos-store/Cargo.toml crates/octos-store/Cargo.toml
COPY crates/octos-server/Cargo.toml crates/octos-server/Cargo.toml
COPY crates/octos-cli/Cargo.toml crates/octos-cli/Cargo.toml

RUN mkdir -p crates/octos-llm/src && touch crates/octos-llm/src/lib.rs && \
    mkdir -p crates/octos-kernel/src && touch crates/octos-kernel/src/lib.rs && \
    mkdir -p crates/octos-harness/src && touch crates/octos-harness/src/lib.rs && \
    printf 'fn main() {}\n' > crates/octos-harness/src/main.rs && \
    mkdir -p crates/octos-ui-protocol/src && touch crates/octos-ui-protocol/src/lib.rs && \
    mkdir -p crates/octos-store/src && touch crates/octos-store/src/lib.rs && \
    mkdir -p crates/octos-server/src && touch crates/octos-server/src/lib.rs && \
    mkdir -p crates/octos-cli/src && printf 'fn main() {}\n' > crates/octos-cli/src/main.rs

RUN cargo build --release --locked --bin octos 2>/dev/null || true

# Copy workspace sources and build final release binary
COPY model_catalog.json ./
COPY crates crates
RUN find crates -name '*.rs' -exec touch {} + && \
    cargo build --release --locked --bin octos

# ============================================================
# Stage 2: Minimal runtime image
# ============================================================
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        git \
        ripgrep \
        bubblewrap \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/octos /usr/local/bin/octos

RUN mkdir -p /root/.octos /workspace
WORKDIR /workspace

EXPOSE 8080

ENTRYPOINT ["octos"]
CMD ["serve", "--host", "0.0.0.0", "--port", "8080"]
