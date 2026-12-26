# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS lored-builder

ARG CARGO_PROFILE=debug
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY tools ./tools

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/app/target,sharing=locked \
    if [ "$CARGO_PROFILE" = "release" ]; then \
        cargo build --locked --release -p lore-server --bin lored && \
        cp /app/target/release/lored /usr/local/bin/lored; \
    else \
        cargo build --locked -p lore-server --bin lored && \
        cp /app/target/debug/lored /usr/local/bin/lored; \
    fi

FROM debian:bookworm-slim AS runtime

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        openssh-server \
        git \
        sqlite3 \
        ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY --from=lored-builder /usr/local/bin/lored /usr/local/bin/lored
RUN chmod 0755 /usr/local/bin/lored

RUN groupadd --system git && \
    useradd --system --home-dir /home/git --shell /bin/sh --gid git --create-home git && \
    useradd --system --home-dir /var/lib/lore --shell /bin/sh --create-home lore && \
    usermod -aG git lore && \
    usermod -p '*' lore && \
    usermod -p '*' git

# Suppress MOTD completely so stdout stays strictly clean for NDJSON, and ensure
# both `lore` and `git` create group-writable (0660) SQLite WAL/SHM files.
RUN rm -f /etc/motd /etc/update-motd.d/* && \
    sed -i '/pam_motd\.so/s/^/# /' /etc/pam.d/sshd && \
    printf '\nsession optional pam_umask.so umask=0007\n' >> /etc/pam.d/sshd

COPY docker/sshd_config /etc/ssh/sshd_config
COPY docker/single-vps/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod 0755 /usr/local/bin/entrypoint.sh

EXPOSE 22
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
