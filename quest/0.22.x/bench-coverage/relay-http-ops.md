# [S] Benchmark relay public HTTP and internal ops endpoints on swole

## Goal

`rs/moq-relay/benches/relay_endpoints.rs` measures the relay's public HTTP
endpoints (`/announced`, `/fetch/*`) and internal operational endpoints
(`/metrics`, `/sessions`, `/nodes`, `POST /sessions/revalidate`) across
broadcast, poller, and live-session counts on `swole`, wired into Nightly
(`sh/gh/nightly.sh`).

Non-goals: optimizing axum handlers or changing HTTP response formats.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): deterministic `swole` target
in `0.22.x`, wired into Nightly.

`rs/moq-relay/benches/` currently covers HTTP admission (`http_auth`), idle
request accounting (`http_idle`), and auth lease revalidation (`auth`), but
none of the relay's data-serving or operational scrape endpoints that run
under thousands of live sessions and broadcasts.

Implement `rs/moq-relay/benches/relay_endpoints.rs` (workspace-unique name)
using `swole::bench` (driving the real axum routers from `web.rs` and
`internal.rs` in-process via `tower::ServiceExt::oneshot` or loopback HTTP to
avoid external noise):

- **`/announced` (`web_announced`):** sweep announced broadcasts (64, 1024,
  4096) x concurrent requests (1, 16) for root and prefix-scoped queries.
  Validate HTTP 200 and compare the newline-delimited text response lines
  against the exact expected broadcast paths.
- **`/fetch/*` (`web_fetch`):** sweep concurrent HTTP fetchers (1, 16, 64) x
  payload size (4 KiB, 256 KiB) against a live cached broadcast, verifying
  HTTP 200 and complete response bytes.
- **Internal ops endpoints (`internal_ops`):** populate a relay with live
  sessions (128, 1024, 4096) and sweep `/metrics`, `/sessions`, `/nodes`, and
  `POST /sessions/revalidate` scrapes:
  - `/metrics`, `/sessions`, and `/nodes`: verify HTTP 200 and expected
    rendered entries.
  - `POST /sessions/revalidate`: match live sessions, require HTTP `202
    Accepted`, and verify the response lists the exact expected nudged
    session IDs.
- Register `[[bench]] name = "relay_endpoints"` in `rs/moq-relay/Cargo.toml`
  and add `--bench relay_endpoints` to `sh/gh/nightly.sh`.

Public API: none. Wire: none.
