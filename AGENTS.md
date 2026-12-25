# AGENTS.md

Dynamic DNS updater for OVH `A` records. It must run well on small devices such as routers (RouterOS
containers), so memory, image size and never writing to flash matter. Code, comments and README are in
English; UI text in Spanish. The README is for any user: no references to a particular installation.

## Checks

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Layout

- `src/config.rs`: defaults, `local.yml`, `CONFIG_JSON`, and validation.
- `src/ip.rs`: public address detection. `src/ovh.rs`: OVH client and record updates.
- `src/updater.rs`: one sync at a time, accounts in parallel. `src/scheduler.rs`: periodic runs.
- `src/state.rs`: in-memory snapshot and history. `src/http.rs`: routes, auth, limits, SSE.
- `public/`: UI without build step, embedded in the binary. Shared with ovh-dns-updater-ng, so its API
  payloads must stay compatible.
- `tests/service/`: end-to-end tests against a fake OVH that verifies signatures.

The DNS path is blocking code on purpose. Only HTTP and the scheduler are async, on one thread.

## Releasing

Work happens on `develop` in GitLab (`origin`). GitHub (`github`) mirrors `main` and the tags.

1. Bump the version in `Cargo.toml` and `Cargo.lock`, and bring the change to `main`.
2. Tag it `vX.Y.Z` and push `main` and the tag to both remotes.

GitLab builds an image for each change on `develop` and for each tag, and publishes it to its own
registry:

- `develop` publishes only `<short-sha>-dev`.
- A `vX.Y.Z` tag publishes `X.Y.Z` and moves `latest`. Nothing else moves `latest`.
- Any other tag, such as `v1.2.0-rc1`, publishes its version and leaves `latest` alone.
- A tag whose version differs from the one in `Cargo.toml` fails without publishing.

Each image also leaves its `-amd64` and `-arm64` tags in the registry.

GitHub publishes tags to GHCR and Docker Hub, using the `DOCKERHUB_USERNAME` variable and the
`DOCKERHUB_TOKEN` secret (read and write).

GitLab runs the two jobs on separate project runners:

- `test`, tagged `pruebas`: any branch, no Docker socket.
- `build_image`, tagged `imagenes`: Docker socket, protected branches and tags only. `v*` tags must be
  protected in GitLab, or their image is not published.

Each runner only accepts the images in its `allowed_images`, so changing a job's image also means
adding it there.

## Rules that are easy to break

- Never write to a record whose `subDomain` differs from the configured one, whatever OVH's filter
  returned. Always send `subDomain`, even empty.
- Refresh every managed zone on each sync, even if no record changed: it repairs earlier failed refreshes.
- Missing records are reported, never created.
- Published addresses must be public IPv4, whether detected or given to `setip`. Do not follow redirects
  from providers.
- Use `Instant` for signatures, uptime and scheduling. The router has no reliable clock at boot. Read
  OVH's time again on each sync: `Instant` drifts too.
- Requests to OVH need an overall deadline, and a POST without data must send `Content-Length: 0`.
- Errors from OVH are redacted inside `ovh::Client`. API clients get generic messages; details go to the
  log and the authenticated status.
- Validation errors never include configured values.
- Never commit `config/local.*`. Tests never contact OVH or real IP providers.
