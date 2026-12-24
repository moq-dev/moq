# [M] Include in-flight HTTP media reads in a draining relay's final stats

## Goal

A draining relay's final stats include every HTTP media read it served, without extending the drain past its deadline.

Non-goals: adding new public API to `moq-relay` or `moq-net`, holding the drain open for idle HTTP keep-alive connections, or refusing plain HTTP probe routes (`/health`, `/ready`) after drain admission closes.

## Plan

Decided 2026-12-24 (`/quest-import` triage of [#13544](https://github.com/moq-dev/moq/issues/13544)): ✅ hold final stats while in-flight HTTP media requests finish (bounded by the drain deadline) and send `Connection: close` on HTTP/1.1 responses while draining, with no new public API (rejected: adding a public stats-only guard for embedders; closing as a minor shutdown tail).

### Design note: tracking in-flight HTTP requests in `Web::serve` vs `stats.request(..)`

Inspecting `rs/moq-relay`, `rs/moq-net/src/stats.rs`, and `rs/moq-hls/src/server/mod.rs` shows why tracking in-flight HTTP requests in `Web::serve` strictly dominates keying the hold on live `moq_net::stats::Handle::request` contexts while still needing **zero new public API**:

- Built-in `/fetch` (`rs/moq-relay/src/web.rs:1170`) and `/announced` call `admit_http` (`:1096-1103`), which takes `stats.tier(..).request(..)` and holds it through `ServeGroup` body streaming.
- However, embedders mounting HTTP media routes via `Relay::with_web` (such as a pooled `moq_hls::Server`) meter per-scope origins through long-lived `stats.session(..)` handles that linger past viewer departure (`window + IDLE_GRACE`) rather than per-request `stats.request(..)` contexts. Keying the hold on `stats.request(..)` alone would miss those embedder HTTP media reads, while keying on `stats.session(..)` would stall on idle pool linger.
- Every built-in HTTP route (`/fetch`, `/announced`) and every embedder HTTP media route mounted via `Relay::with_web` runs through `Web::serve` (`rs/moq-relay/src/web.rs:527`). Tracking active HTTP request+body lifetimes directly inside `Web::serve`'s middleware layer (excluding `101 Switching Protocols` WebSocket upgrades, which already use `shutdown.serve()`) covers both built-in and embedded HTTP media reads automatically, never hangs on idle keep-alive sockets or idle HLS pools, and requires zero public API changes.

### Root cause

- `rs/moq-relay/src/cluster.rs:2547-2575` calls `producer.finish()` as soon as `shutdown.accepted_left()` resolves, and `Relay::run_inner` (`rs/moq-relay/src/relay.rs:965-990`) drops `running` (the stats publisher task) and begins `cluster.begin_close()` as soon as `shutdown.drained()` finishes.
- `rs/moq-relay/src/shutdown.rs` (`accepted_left` at `:376`, `drained` at `:403`, `close_idle` at `:577`) counts only `Serving` MoQ sessions (`state.tally.open > state.links`) plus initial accept `admission`.
- `SetConnectionExtensions::call` (`rs/moq-relay/src/web.rs:902-921`) deliberately releases `admission` on the first plain HTTP request's headers (and on HTTP/2 ALPN before headers), pinned by `plain_first_web_request_releases_drain` (`:3599`) and `h2_alpn_releases_admission_before_headers` (`:3612`), so idle keep-alive sockets do not stall shutdown.
- As a result, once no MoQ sessions remain on a draining relay, `accepted_left()` and `drained()` resolve immediately, ending stats publishing and tearing down dialed cluster links while an in-flight `/fetch` (`ServeGroup`) or embedded HTTP media read is still streaming, or while a client sends another request over a reused keep-alive connection.

### Implementation

1. **Internal in-flight HTTP request tracking on `shutdown::Observer` (`rs/moq-relay/src/shutdown.rs`)**:
   - Add an internal (crate-private) counter on `shutdown::State` (e.g. `http: usize`, separate from `Tally::open` and `Drained::forced` so MoQ session tallies remain unchanged) and a crate-private RAII guard method (e.g. `serve_http(&self)`) that increments only while `deadline().is_none_or(|d| Instant::now() < d)` (or tracks active requests bounded by `expired()`).
   - Update `accepted_left()` (`:376`), `wait_accepted` / dialed-link `close_idle` (`:577`), and `drained()` (`:403`) so that once draining starts they wait until both MoQ sessions and counted in-flight HTTP requests have finished, **or** `self.expired()` fires (never extending any drain phase past `window.deadline`, and checking both `external` and `peers` in two-phase `Config::cluster_shutdown` drains).
   - Ensure `producer.finish()` runs and flushes its final stats frame before `Relay::run_inner` tears down the cluster/stats publisher (verify ordering with existing `drain_dialed.rs:391` `stats_end_with_the_accepted_sessions`).
2. **Track request+body lifetime and close keep-alive when draining in `Web::serve` (`rs/moq-relay/src/web.rs`, `rs/moq-relay/src/listener.rs`)**:
   - Add a crate-private middleware layer inside `Web::serve` (`rs/moq-relay/src/web.rs:537`) that:
     - Acquires the internal `shutdown` HTTP request guard when a non-WebSocket HTTP request enters the router, and attaches it to the returned `axum::body::Body` (via a tiny wrapper `http_body::Body` that holds the guard until EOF, error, or drop) so streaming responses like `ServeGroup` (`/fetch`) and embedded media responses keep the guard until the last byte is read or the client disconnects.
     - Releases the guard immediately if the response is a `101 Switching Protocols` WebSocket upgrade (which is tracked via `shutdown.serve()`).
     - When `state.shutdown.is_draining()` is true on an HTTP/1.1 (non-`101`) response, sets `Connection: close` (matching `ready_response` at `rs/moq-relay/src/web.rs:987`) so clients stop reusing keep-alive sockets for late requests during a drain. Do not emit `Connection: close` on HTTP/2 responses (forbidden by RFC 9113 §8.2.2); where `rs/moq-relay/src/listener.rs` drives hyper's `auto` connection loop, initiate graceful shutdown (H2 `GOAWAY` / H1 close after the in-flight response) when the relay begins draining.
   - Preserve existing behavior for idle keep-alive sockets (`plain_first_web_request_releases_drain` at `:3599`, `h2_alpn_releases_admission_before_headers` at `:3612`, and `committed_drain_refuses_upgrades_but_serves_plain_http` at `:3712`).
3. **Tests (`rs/moq-relay/src/web.rs`, `rs/moq-relay/src/shutdown.rs`, `rs/moq-relay/tests/integration/drain_dialed.rs`)**:
   - In-flight `/fetch` streaming a group when drain starts: final stats include its request count and served bytes/frames/groups, and the drain completes promptly once the response finishes (before the deadline).
   - In-flight embedded HTTP media route (mounted via `Relay::with_web` metering through a pooled origin) when drain starts: final stats include its served bytes before `producer.finish()`.
   - Stalled HTTP media response past the drain deadline: drain still finishes at the deadline without hanging.
   - HTTP/1.1 response while draining carries `Connection: close` (and HTTP/2 response does not carry `Connection: close` and shuts down cleanly after in-flight streams).
   - Existing pinned tests (`plain_first_web_request_releases_drain`, `h2_alpn_releases_admission_before_headers`, `committed_drain_refuses_upgrades_but_serves_plain_http`, `a_stats_collector_frees_a_dialed_link`) continue to pass.
   - Run `just check` and `just api-diff --deny`.

Public API: none. Wire: none.

## Closes

- [#13544](https://github.com/moq-dev/moq/issues/13544)
