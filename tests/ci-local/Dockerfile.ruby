# Official Ruby image + Rust 1.98 toolchain for the Ruby gem and Rails demo CI jobs.

ARG RUBY_IMAGE=ruby@sha256:84184c9e2c368885a1d0c93ad1953c33d81081058d274b87b4aa6f3e209e5d16
FROM ${RUBY_IMAGE}

ARG RUST_TOOLCHAIN=1.98

ENV DEBIAN_FRONTEND=noninteractive
ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:/usr/local/bundle/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential \
      ca-certificates \
      curl \
      git \
      libffi-dev \
      libsqlite3-dev \
      libyaml-dev \
      pkg-config \
      zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal \
      --default-toolchain "${RUST_TOOLCHAIN}" \
    && ruby --version \
    && bundle --version \
    && rustc --version

WORKDIR /work
