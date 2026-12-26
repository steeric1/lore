# syntax=docker/dockerfile:1

FROM rust:1-slim-bookworm AS rust-base

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY tools ./tools

FROM rust-base AS lored-builder

ARG CARGO_PROFILE=debug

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

FROM rust-base AS lore-hook-builder

ARG CARGO_PROFILE=debug

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/app/target,sharing=locked \
    if [ "$CARGO_PROFILE" = "release" ]; then \
        cargo build --locked --release -p lore-hook --bin lore-hook && \
        cp /app/target/release/lore-hook /usr/local/bin/lore-hook; \
    else \
        cargo build --locked -p lore-hook --bin lore-hook && \
        cp /app/target/debug/lore-hook /usr/local/bin/lore-hook; \
    fi

FROM debian:bookworm-slim AS lore-vps

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        openssh-server \
        sqlite3 \
        ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY --from=lored-builder /usr/local/bin/lored /usr/local/bin/lored
RUN chmod 0755 /usr/local/bin/lored

RUN useradd --system --home-dir /var/lib/lore --shell /bin/sh --create-home lore && \
    usermod -p '*' lore

# Suppress MOTD completely so stdout stays strictly clean for NDJSON.
RUN rm -f /etc/motd /etc/update-motd.d/* && \
    sed -i '/pam_motd\.so/s/^/# /' /etc/pam.d/sshd

COPY docker/sshd_config /etc/ssh/sshd_config
COPY docker/dual-vps/lore-entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod 0755 /usr/local/bin/entrypoint.sh

EXPOSE 22
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]

FROM debian:bookworm-slim AS git-vps

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        openssh-server \
        openssh-client \
        git \
        ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY --from=lore-hook-builder /usr/local/bin/lore-hook /usr/local/bin/lore-hook
RUN chmod 0755 /usr/local/bin/lore-hook

RUN groupadd --system git && \
    useradd --system --home-dir /home/git --shell /bin/sh --gid git --create-home git && \
    usermod -p '*' git

# Suppress MOTD completely so remote Git/SSH output stays clean.
RUN rm -f /etc/motd /etc/update-motd.d/* && \
    sed -i '/pam_motd\.so/s/^/# /' /etc/pam.d/sshd

COPY docker/sshd_config /etc/ssh/sshd_config
RUN sed -i 's/^AllowUsers lore git$/AllowUsers git dev1 dev2/' /etc/ssh/sshd_config && \
    grep -q '^AllowUsers git dev1 dev2$' /etc/ssh/sshd_config
COPY docker/dual-vps/git-entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod 0755 /usr/local/bin/entrypoint.sh

EXPOSE 22
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
