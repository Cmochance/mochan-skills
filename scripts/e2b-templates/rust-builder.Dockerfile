FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    git \
    build-essential \
    pkg-config \
    libsqlite3-dev \
    xz-utils \
    && rm -rf /var/lib/apt/lists/*

RUN export RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH \
    && curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable \
    && /usr/local/cargo/bin/rustup component add rustfmt clippy \
    && /usr/local/cargo/bin/rustup target add aarch64-apple-darwin \
    && ln -sf /usr/local/cargo/bin/cargo /usr/local/bin/cargo \
    && ln -sf /usr/local/cargo/bin/rustc /usr/local/bin/rustc \
    && ln -sf /usr/local/cargo/bin/rustup /usr/local/bin/rustup \
    && ln -sf /usr/local/cargo/bin/cargo-fmt /usr/local/bin/cargo-fmt \
    && ln -sf /usr/local/cargo/bin/cargo-clippy /usr/local/bin/cargo-clippy \
    && chmod -R a+rX /usr/local/rustup /usr/local/cargo \
    && mkdir -p /workspace /usr/local/cargo/registry /usr/local/cargo/git \
    && chmod -R 0777 /workspace /usr/local/cargo

WORKDIR /workspace
