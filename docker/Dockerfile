# chronymon's image, built by .github/workflows/docker.yml: both
# programs, run by entrypoint.sh to watch one CenterClick appliance
# (CHRONYMON_APPLIANCE) and serve its dashboard on port 8323.  Nothing
# here runs on the target platform, so arm64 needs no emulation: the
# builder runs on the build host's and cross-compiles.

FROM --platform=$BUILDPLATFORM rust:1-bookworm AS build
ARG TARGETARCH
RUN if [ "$TARGETARCH" = arm64 ]; then \
      apt-get update && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
    fi
WORKDIR /src
COPY . .
# The toolchain rust-toolchain.toml pins, and the target's standard
# library.
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /target ;; \
      arm64) echo aarch64-unknown-linux-gnu > /target ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac && rustup target add "$(cat /target)"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
RUN cargo build --release --locked --target "$(cat /target)" -p chronymond -p chronymon-web \
    && mkdir -p /out/bin \
    && cp "target/$(cat /target)/release/chronymond" "target/$(cat /target)/release/chronymon-web" /out/bin/

FROM debian:bookworm-slim
COPY --from=build /out/bin/ /usr/local/bin/
COPY docker/entrypoint.sh /usr/local/bin/chronymon-entrypoint
# Started as root, for entrypoint.sh to give the volume, whoever made
# it, to the user both programs then run as.
VOLUME /var/lib/chronymon
EXPOSE 8323
ENTRYPOINT ["/usr/local/bin/chronymon-entrypoint"]
