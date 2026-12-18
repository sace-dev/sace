# syntax=docker/dockerfile:1
# Default image (`docker build .`): the last stage, identical to `runtime`.
# Opt-in verification toolchains (`docker build --target sandbox .`): see docs/SGP_SETUP.md.
FROM rust:1.96.0-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY xtask/ xtask/
RUN cargo build --locked --release --package sace-server --bin sace-server

# `naga` (WGSL / shader validation) for the `sandbox` target only.
FROM rust:1.96.0-bookworm AS naga-build
ARG NAGA_CLI_VERSION=31.0.1
RUN cargo install naga-cli --version "${NAGA_CLI_VERSION}" --locked --root /opt/naga

FROM debian:bookworm-slim AS runtime
LABEL org.opencontainers.image.source="https://github.com/sace-dev/sace"
RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates curl git openssl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 sace \
    && useradd --uid 10001 --gid sace --home-dir /var/lib/sace --no-create-home sace \
    && install -d -m 0700 -o sace -g sace /var/lib/sace
COPY --from=build /src/target/release/sace-server /usr/local/bin/sace-server

COPY --chmod=755 packaging/docker-entrypoint.sh /usr/local/bin/sace-entrypoint

ENV HOME=/var/lib/sace
USER 10001:10001
EXPOSE 8443
VOLUME ["/var/lib/sace"]
# This probe stays inside the container and supports the default self-signed certificate.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD curl --fail --silent --show-error --insecure https://127.0.0.1:8443/healthz
ENTRYPOINT ["/usr/local/bin/sace-entrypoint"]
CMD ["serve"]

# Opt-in: `runtime` plus the toolchains server-side `run_tests` needs for verification
# (z3, rustc / cargo, a JDK + kotlinc, naga). `run_tests` children run inside this container.
FROM runtime AS sandbox
ARG KOTLIN_VERSION=2.5.0
ARG KOTLIN_SHA256=eed3e0c994d7588d27f74e80c5623a97118006d78ed2c5bb756af97903815a27
USER root
RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        z3 gcc libc6-dev pkg-config openjdk-17-jdk-headless unzip \
    && rm -rf /var/lib/apt/lists/* \
    && curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
        --output /tmp/kotlin-compiler.zip \
        "https://github.com/JetBrains/kotlin/releases/download/v${KOTLIN_VERSION}/kotlin-compiler-${KOTLIN_VERSION}.zip" \
    && echo "${KOTLIN_SHA256}  /tmp/kotlin-compiler.zip" | sha256sum --check --strict - \
    && unzip -q /tmp/kotlin-compiler.zip -d /opt \
    && rm /tmp/kotlin-compiler.zip \
    && ln -s /opt/kotlinc/bin/kotlinc /opt/kotlinc/bin/kotlin /usr/local/bin/
# Same toolchain as rust-toolchain.toml, from the official image (no build caches). Owned by the
# runtime user so rustup can add a toolchain a tested repo's own rust-toolchain.toml pins.
COPY --from=rust:1.96.0-bookworm --chown=10001:10001 /usr/local/rustup /usr/local/rustup
COPY --from=rust:1.96.0-bookworm --chown=10001:10001 /usr/local/cargo/bin /usr/local/cargo/bin
COPY --from=naga-build /opt/naga/bin/naga /usr/local/bin/naga
# Standard system dirs stay on PATH; cargo's proxies and `cargo install`ed tools come first.
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/var/lib/sace/.cargo \
    PATH=/var/lib/sace/.cargo/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
USER 10001:10001
RUN z3 --version && rustc --version && cargo --version && kotlinc -version \
    && naga --help > /dev/null

# The default target: the plain runtime image (no toolchains).
FROM runtime
