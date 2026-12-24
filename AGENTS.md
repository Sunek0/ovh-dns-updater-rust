# AGENTS.md

Dynamic DNS updater for OVH `A` records. The main target is a MikroTik RB5009 (arm64, RouterOS
containers), so memory, image size and never writing to flash matter. Code and comments are in
English; UI text and README in Spanish.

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

## Rules that are easy to break

- Never write to a record whose `subDomain` differs from the configured one, whatever OVH's filter
  returned. Always send `subDomain`, even empty.
- Refresh every managed zone on each sync, even if no record changed: it repairs earlier failed refreshes.
- Missing records are reported, never created.
- Detected addresses must be public IPv4. Do not follow redirects from providers.
- Use `Instant` for signatures, uptime and scheduling. The router has no reliable clock at boot.
- Requests to OVH need an overall deadline, and a POST without data must send `Content-Length: 0`.
- Errors from OVH are redacted inside `ovh::Client`. API clients get generic messages; details go to the
  log and the authenticated status.
- Validation errors never include configured values.
- Never commit `config/local.*`. Tests never contact OVH or real IP providers.
