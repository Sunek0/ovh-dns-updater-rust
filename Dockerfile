# syntax=docker/dockerfile:1
# Always builds on the host architecture and cross-compiles, so no emulation is needed.
FROM --platform=$BUILDPLATFORM rust:1.100.1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends python3-venv \
  && python3 -m venv /opt/zig \
  && /opt/zig/bin/pip install --no-cache-dir cargo-zigbuild==0.25.1 ziglang==0.17.1
ENV PATH="/opt/zig/bin:$PATH"
RUN rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
WORKDIR /src
# One download for both platforms: they build at the same time and cannot share a cache mount.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/lib.rs && cargo fetch --locked
COPY . .
ARG TARGETARCH
RUN --mount=type=cache,target=/src/target,id=target-$TARGETARCH \
    set -eu; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl ;; \
      arm64) target=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    cargo zigbuild --release --frozen --target "$target"; \
    install -D -m 755 "target/$target/release/ovh-dns-updater-rust" /out/ovh-dns-updater-rust; \
    install -d -m 755 /out/config; \
    install -m 644 config/local.example.yml /out/config/

FROM scratch
# RouterOS fills a new mount with what the image has there, so the example reaches the router.
# The unprivileged user must be able to enter that directory.
COPY --from=build /out/ /
USER 65532:65532
EXPOSE 3000
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=60s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/ovh-dns-updater-rust", "healthcheck"]
ENTRYPOINT ["/ovh-dns-updater-rust"]
