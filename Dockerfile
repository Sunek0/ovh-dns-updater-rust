# syntax=docker/dockerfile:1
# Always builds on the host architecture and cross-compiles, so no emulation is needed.
FROM --platform=$BUILDPLATFORM rust:1.100.1-slim-trixie AS build
# Do not upgrade ziglang without measuring memory over many syncs: 0.17 replaces musl's malloc with
# Zig's SmpAllocator, which keeps freed memory, and the resident size grows without bound.
RUN apt-get update && apt-get install -y --no-install-recommends python3-venv \
  && python3 -m venv /opt/zig \
  && /opt/zig/bin/pip install --no-cache-dir cargo-zigbuild==0.25.1 ziglang==0.15.2
ENV PATH="/opt/zig/bin:$PATH"
RUN rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
WORKDIR /src
# One download for both platforms: they build at the same time and cannot share a cache mount.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/lib.rs && cargo fetch --locked
COPY . .
ARG TARGETARCH
# The release binary is stripped, so the malloc is checked on a small unstripped one.
# The cache id names the Zig version, and must change with it: Cargo does not relink when only Zig
# changes, so the cached binary would keep the old libc.
RUN --mount=type=cache,target=/src/target,id=target-zig0.15.2-$TARGETARCH \
    set -eu; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl; zig_target=x86_64-linux-musl ;; \
      arm64) target=aarch64-unknown-linux-musl; zig_target=aarch64-linux-musl ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    printf '#include <stdlib.h>\nint main(void) { void *volatile p = malloc(1); free(p); return 0; }\n' \
      > /tmp/probe.c; \
    python-zig cc -target "$zig_target" -static -o /tmp/probe /tmp/probe.c; \
    grep -q __libc_malloc_impl /tmp/probe && ! grep -q SmpAllocator /tmp/probe \
      || { echo "ziglang does not link musl's malloc: see the note above pip install" >&2; exit 1; }; \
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
