# ============================================================
# Stage 1: Build the octos 3.0.0 binary (9-crate workspace)
# ============================================================
FROM rust:1.97-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        cmake \
        git \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Cache workspace dependency compilation
COPY Cargo.toml Cargo.lock ./
COPY crates/octos-llm/Cargo.toml crates/octos-llm/Cargo.toml
COPY crates/octos-embed/Cargo.toml crates/octos-embed/Cargo.toml
COPY crates/octos-kernel/Cargo.toml crates/octos-kernel/Cargo.toml
COPY crates/octos-memory/Cargo.toml crates/octos-memory/Cargo.toml
COPY crates/octos-harness/Cargo.toml crates/octos-harness/Cargo.toml
COPY crates/octos-ui-protocol/Cargo.toml crates/octos-ui-protocol/Cargo.toml
COPY crates/octos-store/Cargo.toml crates/octos-store/Cargo.toml
COPY crates/octos-server/Cargo.toml crates/octos-server/Cargo.toml
COPY crates/octos-cli/Cargo.toml crates/octos-cli/Cargo.toml

RUN mkdir -p crates/octos-llm/src && touch crates/octos-llm/src/lib.rs && \
    mkdir -p crates/octos-embed/src && touch crates/octos-embed/src/lib.rs && \
    mkdir -p crates/octos-kernel/src && touch crates/octos-kernel/src/lib.rs && \
    mkdir -p crates/octos-memory/src && touch crates/octos-memory/src/lib.rs && \
    mkdir -p crates/octos-harness/src && touch crates/octos-harness/src/lib.rs && \
    mkdir -p crates/octos-ui-protocol/src && touch crates/octos-ui-protocol/src/lib.rs && \
    mkdir -p crates/octos-store/src && touch crates/octos-store/src/lib.rs && \
    mkdir -p crates/octos-server/src && touch crates/octos-server/src/lib.rs && \
    mkdir -p crates/octos-cli/src && printf 'fn main() {}\n' > crates/octos-cli/src/main.rs

RUN cargo build --release --locked --bin octos 2>/dev/null || true

# Copy workspace sources and build final release binaries (octos + pre-bundled octos-office)
COPY model_catalog.json ./
COPY crates crates
RUN find crates -name '*.rs' -exec touch {} + && \
    cargo build --release --locked --bin octos && \
    OFFICE_REV=$(awk '/name: *"office"/ { in_office = 1; next } in_office && /rev:/ { sub(/.*rev: *"/, ""); sub(/".*/, ""); print; exit }' crates/octos-server/src/ext.rs) && \
    [ "${#OFFICE_REV}" -eq 40 ] && \
    mkdir -p /tmp/octos-office /src/bundled-skills/office && \
    git -C /tmp/octos-office init -q && \
    git -C /tmp/octos-office fetch -q --depth=1 https://github.com/octos-org/octos-office.git "$OFFICE_REV" && \
    git -C /tmp/octos-office checkout -q --detach FETCH_HEAD && \
    bash -c 'set -euo pipefail; source /tmp/octos-office/scripts/prepare-pptx-fonts.sh && cargo build --release --locked --manifest-path /tmp/octos-office/Cargo.toml --bin octos-office' && \
    cp /tmp/octos-office/target/release/octos-office /src/target/release/octos-office && \
    cp /tmp/octos-office/SKILL.md /src/bundled-skills/office/SKILL.md && \
    for sub in /tmp/octos-office/skills/*; do \
        [ -f "$sub/SKILL.md" ] || continue; \
        cp -R "$sub" "/src/bundled-skills/$(basename "$sub")"; \
    done && \
    rm -rf /tmp/octos-office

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
COPY --from=builder /src/target/release/octos-office /usr/local/bin/octos-office
COPY --from=builder /src/bundled-skills /usr/local/share/octos/bundled-skills

RUN groupadd --gid 1000 octos && \
    useradd --uid 1000 --gid 1000 --create-home --home-dir /home/octos --shell /bin/bash octos && \
    mkdir -p /home/octos/.octos /workspace && \
    chown -R octos:octos /home/octos /workspace

USER octos
ENV HOME=/home/octos
WORKDIR /workspace

EXPOSE 8080

ENTRYPOINT ["octos"]
CMD ["serve", "--host", "0.0.0.0", "--port", "8080"]
