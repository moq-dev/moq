# [S] Map HTTP /fetch errors accurately, log failures, and bound stalled reads when listen.timeout is None

## Goal

Relay HTTP `/fetch` reports accurate HTTP status codes with structured logs instead of silent 500s, and releases upstream feeds and auth leases on stalled HTTP readers even when `listen.timeout` is `None`.

## Plan

Verified state on `main`:
- `rs/moq-relay/src/web.rs:1241-1247`: `serve_fetch` maps `NotFound | Skip | Old` to `404` and silently collapses every other `moq_net::Error` (`Unauthorized`, `Expired`, `TooManyRequests`, `Unroutable`, `Dropped`, `Evicted`, `Transport`, `Timeout`, `MalformedTrack`) into `Err(_) => StatusCode::INTERNAL_SERVER_ERROR` with zero logging.
- `rs/moq-relay/src/web.rs:1275-1330`: while dropping `ServeGroup` on client abort already ends the auth lease with `Reason::Dropped` via `Held::drop` (`rs/moq-auth/src/lease.rs:509-519`) and `rs/moq-relay/src/listener.rs` already closes stalled HTTP connections under default `listen.timeout`, `self.deadline` and `lease.ended()` are polled only inside `ServeGroup::next()` when hyper pulls the response body. When `listen.timeout` is `None`, a stalled HTTP reader leaves `Fetched._feed` (`rs/moq-relay/src/fetch.rs:7`) and its auth lease pinned indefinitely.

Implementation:
- Classify fetch failures in `rs/moq-relay/src/web.rs` through `moq_net::Error`'s typed protocol accessors (`err.session()`, `err.stream()`, `err.busy()`, never matching on error strings) matching `rs/moq-relay/src/auth.rs:247-257`:
  - `NotFound` / `Skip` / `Old` -> `404 Not Found`
  - `StreamError::Unauthorized` / `SessionError::Unauthorized` -> `403 Forbidden`
  - `SessionError::Expired` / `SessionError::MalformedAuthToken` -> `401 Unauthorized`
  - `SessionError::TooManyRequests` / `busy()` -> `429 Too Many Requests`
  - `Timeout` / `ControlTimeout` / `DeliveryTimeout` -> `504 Gateway Timeout`
  - Upstream route/transport/eviction failures (`Unroutable`, `Dropped`, `Evicted`, `Transport`, `Cancel`) -> `502 Bad Gateway`
  - Remaining unexpected errors -> `500 Internal Server Error`
- Emit a structured `tracing::warn!(%err, %broadcast, %track, status = %status.as_u16(), "fetch failed")` log for every non-404 failure (and `debug!` for 404 misses).
- Ensure a stalled HTTP reader cannot pin `Fetched._feed` or `lease` past `self.deadline` / `lease.ended()` even when `listen.timeout` is `None` (release `_feed` and end the lease promptly once `deadline` or `lease.ended()` fires without waiting for hyper to poll `ServeGroup::next()`).

Verification:
- Deterministic integration tests in `rs/moq-relay/src/web.rs` covering:
  - Distinct HTTP status codes (`404`, `403`, `401`, `429`, `504`, `502`, `500`) across the mapped `moq_net::Error` variants.
  - A stalled HTTP client with `listen.timeout = None` releasing the upstream subscription and auth lease once the fetch deadline or lease revocation fires.
- Run `quest gate just rs check` and `quest gate cargo test -p moq-relay`.

Public API: none. Wire: none.
