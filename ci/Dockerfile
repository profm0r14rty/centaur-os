# CentaurOS CI parity image.
#
# The point is to reproduce a hosted GitHub runner: Ubuntu 24.04, the same apt
# boot packages, the toolchain pinned by rust-toolchain.toml, and the pinned
# Limine release. The image deliberately does NOT receive /dev/kvm at run time,
# which is what makes `ci-container qtest-core` a faithful TCG reproduction.
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    LIMINE_DIR=/opt/limine-binary \
    PATH=/usr/local/cargo/bin:/opt/limine-binary:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    CARGO_TERM_COLOR=always

# Exactly the boot packages the workflows install, plus the small base needed
# to build Rust code and unpack the Limine archive.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        curl \
        git \
        make \
        xz-utils \
        qemu-system-x86 \
        ovmf \
        xorriso \
        mtools \
    && rm -rf /var/lib/apt/lists/*

# Keep the toolchain in sync with rust-toolchain.toml. `miri` is extra because
# the miri jobs need it; the other components are the pinned set.
ARG RUST_TOOLCHAIN=nightly-2026-11-26
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain "${RUST_TOOLCHAIN}" \
            -c rust-src -c llvm-tools-preview -c clippy -c rustfmt -c miri \
    && chmod -R a+rwX /usr/local/rustup /usr/local/cargo

# Pinned Limine binary release, verified by the same checksum as the workflow.
ARG LIMINE_VERSION=12.11.1
ARG LIMINE_SHA256=493312624a0a7a3afadcf8e9993f5418a87258d6b54f9d7ebb914037fe089220
RUN curl -sSL \
        "https://github.com/limine-bootloader/limine/releases/download/v${LIMINE_VERSION}/limine-binary.tar.xz" \
        -o /tmp/limine-binary.tar.xz \
    && echo "${LIMINE_SHA256}  /tmp/limine-binary.tar.xz" | sha256sum -c - \
    && tar -xf /tmp/limine-binary.tar.xz -C /opt \
    && make -C /opt/limine-binary \
    && rm /tmp/limine-binary.tar.xz

# Tools the docs and supply-chain jobs install in the workflows. Installing
# them in the image keeps `ci-container <job>` identical to the hosted job.
RUN cargo install mdbook --version 0.5.4 --locked \
    && cargo install mdbook-mermaid --version 0.17.1 --locked \
    && cargo install typos-cli --version 1.52.2 --locked \
    && cargo install cargo-deny --locked \
    && cargo install cargo-audit --locked \
    && cargo install cargo-fuzz --locked

# A writable target directory for the named volume and a home for non-root
# container users (podman --userns=keep-id / docker --user). The tool installs
# above created root-owned cargo caches, so make them writable too.
RUN chmod -R a+rwX /usr/local/rustup /usr/local/cargo \
    && mkdir -p /workspace/target /tmp/home \
    && chmod 777 /workspace/target /tmp/home

WORKDIR /workspace
