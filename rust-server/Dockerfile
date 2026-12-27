# syntax=docker/dockerfile:1

FROM ubuntu:22.04 AS development

ARG DEBIAN_FRONTEND="noninteractive"
ENV HOME="/root"
ENV PATH="/root/.cargo/bin:${PATH}"
ENV RUSTUP_HOME="/root/.rustup"
ENV CARGO_HOME="/root/.cargo"

# Install build deps and development tools
RUN apt-get update -qq && apt-get upgrade -qq && \
    apt-get install -qq apt-utils && \
    dpkg --add-architecture i386 && \
    apt-get update -qq && \
    apt-get install -qq \
    build-essential \
    curl \
    ca-certificates \
    bzip2 \
    pkg-config \
    libssl-dev \
    libudev-dev \
    gcc-multilib \
    libc6-dev-i386 \
    git \
    vim

# Install Rust with specific toolchain and verify installation
# Keep this aligned with arch-network's recommended toolchain for cargo-build-sbf.
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.84.1 && \
    echo 'source "$HOME/.cargo/env"' >> ~/.bashrc && \
    /bin/bash -c "source $HOME/.cargo/env && \
    cargo --version && \
    rustc --version"

# Install Solana / Agave toolchain (Anza source; agave-install update no longer supported)
ARG SOLANA_VERSION="3.1.8"
RUN set -e; \
    curl --retry 5 --retry-all-errors --retry-delay 3 --http1.1 -sSfL https://release.anza.xyz/v${SOLANA_VERSION}/install -o /tmp/install.sh && \
    sh /tmp/install.sh && \
    ln -sf /root/.local/share/solana/install/active_release/bin /usr/local/solana && \
    ln -sf /usr/local/solana/solana /usr/local/bin/solana && \
    ln -sf /usr/local/solana/cargo-build-sbf /usr/local/bin/cargo-build-sbf
ENV PATH="/usr/local/solana:${PATH}"

WORKDIR /app

# Verify installations
RUN echo "Verifying installations..." && \
    cargo --version && \
    rustc --version && \
    solana --version

# Base layer with OS and tools
FROM ubuntu:22.04 AS base

# Install common dependencies
RUN apt-get update -qq && \
    apt-get install -qq apt-utils && \
    dpkg --add-architecture i386 && \
    apt-get update -qq && \
    apt-get install -qq \
    build-essential curl ca-certificates bzip2 pkg-config libssl-dev \
    libudev-dev gcc-multilib libc6-dev-i386 git vim

# Create non-root user
RUN groupadd -r appuser && useradd -r -g appuser appuser

# Install Rust toolchain
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.84.1
ENV PATH="/root/.cargo/bin:${PATH}"
ENV RUSTUP_HOME="/root/.rustup"
ENV CARGO_HOME="/root/.cargo"

# IDL extraction invokes cargo with the nightly toolchain. Install it in the
# image so a build does not download a toolchain or write the shared rustup dir.
RUN rustup toolchain install nightly --profile minimal

# Install Solana / Agave toolchain (Anza source; agave-install update no longer supported)
ARG SOLANA_VERSION="3.1.8"
RUN set -e; \
    curl --retry 5 --retry-all-errors --retry-delay 3 --http1.1 -sSfL https://release.anza.xyz/v${SOLANA_VERSION}/install -o /tmp/install.sh && \
    sh /tmp/install.sh && \
    ln -sf /root/.local/share/solana/install/active_release/bin /usr/local/solana && \
    ln -sf /usr/local/solana/solana /usr/local/bin/solana && \
    ln -sf /usr/local/solana/cargo-build-sbf /usr/local/bin/cargo-build-sbf
ENV PATH="/usr/local/solana:${PATH}"

# Verify installations in base image
RUN echo "Verifying base image installations..." && \
    cargo --version && \
    rustc --version && \
    /usr/local/bin/solana --version && \
    /usr/local/bin/cargo-build-sbf --version

# Prefetch Solana platform-tools + link rustup 'solana' toolchain during image build.
# This avoids first-request races in production where multiple concurrent builds (e.g. warmup + user build)
# can partially download/extract platform-tools and cause "not a directory .../platform-tools/rust/bin".
# It's OK if the dummy build fails after toolchain setup; we only care that the toolchain is installed.
RUN set -e; \
    mkdir -p /tmp/sbf-prefetch/src; \
    printf '%s\n' \
      '[package]' \
      'name = "sbf_prefetch"' \
      'version = "0.1.0"' \
      'edition = "2021"' \
      '' \
      '[lib]' \
      'crate-type = ["cdylib"]' \
      '' \
      '[dependencies]' \
      > /tmp/sbf-prefetch/Cargo.toml; \
    printf '%s\n' \
      '#![no_std]' \
      '' \
      '// Intentionally minimal; this may fail later due to missing panic handler, but' \
      '// cargo-build-sbf will have already downloaded platform-tools and linked the toolchain.' \
      '#[no_mangle]' \
      'pub extern "C" fn entrypoint() {}' \
      > /tmp/sbf-prefetch/src/lib.rs; \
    cargo build-sbf --manifest-path /tmp/sbf-prefetch/Cargo.toml --sbf-out-dir /tmp/sbf-prefetch/target/deploy || true; \
    rm -rf /tmp/sbf-prefetch

# Create a separate stage for dependencies
FROM base AS cargo-deps
WORKDIR /app
COPY Cargo.toml ./
RUN touch Cargo.lock
COPY Cargo.lock ./
# Create minimal src directory with dummy main.rs
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs
# Fetch all dependencies
RUN cargo fetch

# Development image with cached dependencies
FROM base AS dev-cached
WORKDIR /app
# Development-specific setup would go here

# Builder stage - uses the cached dependencies
FROM cargo-deps AS builder
WORKDIR /app
COPY Cargo.toml ./
RUN touch Cargo.lock
COPY Cargo.lock ./
# Copy the actual source code
COPY src ./src
COPY programs ./programs
# Build the release binary
RUN cargo build --release
# Fetch all dependencies
RUN cargo fetch

# Prefetch the private arch-network SDK and vendor every crate a user program
# resolves. The GitHub token is a BuildKit secret on `fetch` only: it is not
# an ARG, not an ENV, and not written to git config. `vendor` does not mount it.
FROM base AS sdk-prefetch
ARG ARCH_NETWORK_GIT=https://github.com/Arch-Network/arch-network
ARG ARCH_NETWORK_REV=854713edfae969a86f217c1c1cdc673628faf54d
COPY scripts/prefetch-arch-sdk.sh /usr/local/bin/prefetch-arch-sdk.sh
COPY sdk-vendor /tmp/sdk-vendor
RUN chmod +x /usr/local/bin/prefetch-arch-sdk.sh
RUN --mount=type=secret,id=gh_token \
    ARCH_NETWORK_GIT="${ARCH_NETWORK_GIT}" \
    ARCH_NETWORK_REV="${ARCH_NETWORK_REV}" \
    GH_TOKEN_FILE=/run/secrets/gh_token \
    ARCH_SDK_ROOT=/opt/arch-sdk \
    /usr/local/bin/prefetch-arch-sdk.sh fetch
RUN ARCH_SDK_ROOT=/opt/arch-sdk \
    CARGO_VENDOR_DIR=/opt/cargo-vendor \
    ARCH_CARGO_HOME=/opt/cargo-home \
    CARGO_NET_GIT_FETCH_WITH_CLI=false \
    /usr/local/bin/prefetch-arch-sdk.sh vendor

# Production stage - final lightweight image
FROM base AS production
WORKDIR /app

# Copy the binary and create programs directory structure
COPY --from=builder /app/target/release/arch-server /usr/local/bin/
COPY --from=builder /app/target/release/arch-idl /usr/local/bin/
COPY --from=builder /app/target/release/arch-sandbox-run /usr/local/bin/
RUN mkdir -p /app/programs && chown root:root /app/programs && chmod 711 /app/programs

# Copy programs directory if it exists in the build context
COPY programs /app/programs/

# Programs root is traversable but not listable. Per-project directories are
# created at build time with mode 0700 and a dedicated unprivileged owner.
RUN chown root:root /app/programs && chmod 711 /app/programs

# Copy Rust installations from base
COPY --from=base /root/.cargo /root/.cargo
COPY --from=base /root/.rustup /root/.rustup

# Vendored arch-network SDK and crates.io closure. No git metadata, no token.
COPY --from=sdk-prefetch /opt/arch-sdk /opt/arch-sdk
COPY --from=sdk-prefetch /opt/cargo-vendor /opt/cargo-vendor
COPY --from=sdk-prefetch /opt/cargo-home /opt/cargo-home

COPY sandbox/block_link_local.c /tmp/block_link_local.c
RUN gcc -shared -fPIC -o /usr/local/lib/libblock_link_local.so /tmp/block_link_local.c \
    && rm -f /tmp/block_link_local.c \
    && chmod 755 /usr/local/lib/libblock_link_local.so

# Create necessary directories with proper permissions
RUN mkdir -p /app/programs && \
    chmod 711 /app/programs && \
    chmod 711 /root && \
    chmod -R a-w /root/.cargo /root/.rustup /root/.cache /root/.local /usr/local/solana /opt/arch-sdk /opt/cargo-vendor /opt/cargo-home && \
    chmod +x /usr/local/bin/arch-server /usr/local/bin/arch-idl /usr/local/bin/arch-sandbox-run

# Set environment variables. User compiles inherit these. CARGO_HOME points at
# the vendored config ([net] offline, git-fetch-with-cli = false), not a
# directory a build can use to store a GitHub token.
ENV PORT=8080
ENV RUST_LOG=info
ENV PATH="/root/.cargo/bin:/usr/local/solana:${PATH}"
ENV RUSTUP_HOME="/root/.rustup"
ENV CARGO_HOME="/opt/cargo-home"
ENV ARCH_SDK_ROOT="/opt/arch-sdk"
ENV ARCH_CARGO_HOME="/opt/cargo-home"
ENV CARGO_VENDOR_DIR="/opt/cargo-vendor"
ENV CARGO_NET_OFFLINE="true"
ENV CARGO_NET_GIT_FETCH_WITH_CLI="false"
ENV LD_PRELOAD="/usr/local/lib/libblock_link_local.so"
ENV AWS_EC2_METADATA_DISABLED="true"

# Verify installations in production image
RUN echo "Verifying production image installations..." && \
    cargo --version && \
    rustc --version && \
    /usr/local/bin/solana --version && \
    /usr/local/bin/cargo-build-sbf --version && \
    ls -la /root/.cargo/bin && \
    test -s /opt/arch-sdk/REVISION && \
    test ! -e /opt/arch-sdk/.git && \
    grep -q 'offline = true' /opt/cargo-home/config.toml && \
    grep -q 'git-fetch-with-cli = false' /opt/cargo-home/config.toml && \
    test ! -e /root/.gitconfig

# Health check
HEALTHCHECK --interval=5s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:${PORT}/health || exit 1

# Expose port
EXPOSE ${PORT}

# The server stays root so it can assign a distinct unprivileged user to each
# build. User compiles drop privileges before exec and are refused if that
# drop or Landlock setup fails.
# USER appuser

# Create a startup script
RUN echo '#!/bin/bash\n\
set -e\n\
echo "Starting server with enhanced directory setup..."\n\
\n\
# The SDK was vendored at image build. Do not configure git credentials here:\n\
# an insteadOf URL is what cargo prints when a fetch fails.\n\
rm -f /root/.gitconfig /root/.git-credentials\n\
unset GITHUB_TOKEN GH_TOKEN GITHUB_PAT\n\
unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN\n\
unset AWS_CONTAINER_CREDENTIALS_RELATIVE_URI AWS_CONTAINER_CREDENTIALS_FULL_URI\n\
export AWS_EC2_METADATA_DISABLED=true\n\
export CARGO_NET_OFFLINE=true\n\
export CARGO_NET_GIT_FETCH_WITH_CLI=false\n\
\n\
mkdir -p /app/programs\n\
chown root:root /app/programs\n\
chmod 711 /app/programs\n\
echo "Programs directory ready"\n\
echo "PATH: $PATH"\n\
echo "Checking for cargo-build-sbf:"\n\
which cargo-build-sbf || echo "cargo-build-sbf not found"\n\
exec "$@"' > /usr/local/bin/startup.sh && \
chmod +x /usr/local/bin/startup.sh

# Change the CMD to use the startup script
CMD ["/usr/local/bin/startup.sh", "/usr/local/bin/arch-server"]
