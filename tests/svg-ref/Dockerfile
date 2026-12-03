# Reference SVG rasteriser: rsvg-convert (librsvg) built from a pinned release
# source archive. Test tool only; never a dependency of the engine.
#
# Build from the repository root:
#   docker build -f tests/svg-ref/Dockerfile -t rustyprint-svg-ref:2.62.4 .
#
# The base image is pinned by digest (multi-arch index of debian:trixie-slim).
# The source archive is pinned by SHA-256, the published checksum of the
# release; its Cargo.lock pins every crate by checksum and the build uses
# --locked. Cairo, Pango, HarfBuzz, FreeType and fontconfig come from the
# base image's packages.

ARG BASE_IMAGE=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

FROM ${BASE_IMAGE} AS builder

ARG LIBRSVG_VERSION=2.62.4
ARG LIBRSVG_URL=https://download.gnome.org/sources/librsvg/2.62/librsvg-2.62.4.tar.xz
ARG LIBRSVG_SHA256=c982b8157a054b803493bf994d31e50105eb948dd8da6b4ab9734e8d392712a3
ARG RUST_TOOLCHAIN=1.98.0

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential ca-certificates curl pkg-config xz-utils \
      libcairo2-dev libfontconfig-dev libfreetype-dev libgdk-pixbuf-2.0-dev \
      libglib2.0-dev libharfbuzz-dev libpango1.0-dev libxml2-dev \
    && rm -rf /var/lib/apt/lists/*

RUN curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain "${RUST_TOOLCHAIN}"

WORKDIR /build
RUN curl --proto '=https' --tlsv1.2 -fsSL -o librsvg.tar.xz "${LIBRSVG_URL}" \
    && echo "${LIBRSVG_SHA256}  librsvg.tar.xz" | sha256sum -c - \
    && tar -xf librsvg.tar.xz \
    && mv "librsvg-${LIBRSVG_VERSION}" src

RUN cd src \
    && cargo build --release --locked -p rsvg_convert --bin rsvg-convert \
    && install -Dm755 target/release/rsvg-convert /usr/local/bin/rsvg-convert \
    && rsvg-convert --version

FROM ${BASE_IMAGE}

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      fontconfig libcairo2 libcairo-gobject2 libfontconfig1 libfreetype6 \
      libgdk-pixbuf-2.0-0 libglib2.0-0 libharfbuzz0b libpango-1.0-0 \
      libpangocairo-1.0-0 libpangoft2-1.0-0 libxml2 \
    && rm -rf /var/lib/apt/lists/* /usr/share/fonts /usr/local/share/fonts

COPY --from=builder /usr/local/bin/rsvg-convert /usr/local/bin/rsvg-convert
COPY tests/svg-ref/fonts.conf /etc/svg-ref/fonts.conf
COPY fonts /fonts

# fontconfig reads only this file, which names only /fonts.
ENV FONTCONFIG_FILE=/etc/svg-ref/fonts.conf
RUN fc-cache -f && fc-list : file | sort

WORKDIR /work
USER 65534:65534
