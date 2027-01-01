# [M] Fix relay HTTP/1.1 shutdown, cluster pinning, stats, and auth regressions

## Goal

Fix the verified regressions and security/liveness edge cases introduced across `#15105`, `#15089`, `#15102`, and `#15103` in `moq-relay`, `moq-stats`, and `moq-auth`, with deterministic regression tests failing without each fix:

1. **`moq-relay` HTTP/1.1 shutdown & HTTP client/CORS (`#15105`):**
   - `rs/moq-relay/src/listener/idle.rs:584-615`: eliminate the `Io::closable()` lost wakeup (register/enable `state.http2.notified()` *before* acquiring `state.lock()`), resolve `closable()` for pre-request idle connections (`!http1 && !http2_started && active == 0 && !reading`) so idle accepted connections do not hang shutdown, and handle pipelined HTTP/1.1 request heads cleanly without leaving `reading = true` stuck after a `POST` request-body read (separate body bytes from a pipelined request head or clear `reading` when the request body completes, keeping keep-alive `POST`-with-body shutdown non-stalling).
   - `rs/moq-relay/src/http_client.rs:146-168`: inspect all `Cache-Control` headers via `headers.get_all(header::CACHE_CONTROL)` so a second `Cache-Control: no-store` header is never ignored.
   - `rs/moq-relay/src/web.rs:692-727`: attach `Access-Control-Allow-Origin: *` on `Method::HEAD` as well as `GET`, and check the route's `Allow` header before converting `OPTIONS` `405` responses to `200 OK`.
2. **`moq-relay` `cluster::Peer` multi-fingerprint pinning (`#15089`):**
   - `rs/moq-relay/src/cluster/remote.rs:124-140`: close the unpinned reconnect leak during unpinned-to-pinned upgrades under `--kixel`: do not allow an unpinned `live.connecting` loop (`with_reconnect(true)`) to redial an unpinned leaf if the live session drops while `Renewal::Replacing` is connecting (stop reconnects on the unpinned leg or retire/abort cleanly on disconnect).
   - `rs/moq-relay/src/cluster/start.rs:280-305`: validate static pinned peer TLS configs without binding and tearing down real QUIC UDP sockets per peer (and skip `target.key == own`), and avoid allocating/keeping a dead `shared_client` when no peer uses it.
3. **`moq-stats` aggregator (`#15102`):**
   - `rs/moq-stats/src/aggregate.rs:621-633, 738-786`: when a node departs and `Bucketed::contribute_live` excludes its stale unshared paths, report `changed = true` (even if its intervals were already closed) so downstream consumers receive an updated frame instead of stale paths lingering until an unrelated event.
   - `rs/moq-stats/src/aggregate.rs:766-786`: release pinned retired paths when a node's bucket track has deliberately finished or been unlisted, while preserving `retired_paths_stay_monotonic_while_another_node_is_live` (`rs/moq-stats/src/aggregate/tests.rs:112-121`) so transient reader failures on a still-announced node keep paths monotonic until the next frame arrives.
   - `rs/moq-stats/src/produce.rs:1563, 1578`: remove the dead `let held = &mut paths;` binding and downgrade/rate-limit the per-request rejected prefix `WARN` log.
4. **`moq-auth` mount escape, expired mTLS, and scope widening (`#15103`):**
   - `rs/moq-auth/src/guard.rs:537-559`: parse mount `at` with `moq_net::Path::new(at)` instead of `Prefix` in `rebase_fixed` so valid grants containing literal `*` in mount paths are not rejected.
   - `rs/moq-auth/src/serve.rs:568-571`: return `Reason::Expired` (`SessionError::Expired`) for expired mTLS client certificates instead of `Denial::InvalidToken` (`Reason::Refused`), matching expired JWTs.
   - `rs/moq-auth/src/serve.rs:588-595, 887-915`: reject `policy.expires == Some(Duration::ZERO)` in `Server::validate` so zero-TTL policies cannot leak a session slot in `Server::answer`.
   - `rs/moq-auth/src/key.rs:565-570` & `js/auth/src/key.ts:392-398`: reject `SigningKey::withScope` calls that widen an existing scope in both Rust and JS.

Non-goals: redesigning `cluster::Peer` outside `#15089`'s pinning/reconciliation surface, or changing published wire protocols or public APIs beyond tightening invalid-input rejections (`policy.expires == 0`, widening `withScope`).

## Plan

Decided 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ scope these concrete relay, cluster, stats, and auth regressions into one focused `0.22.0` quest with tight per-bug negative-control tests (rejected: leaving minor parity/edge items to `0.23.x`).

### Steps

1. **`rs/moq-relay` HTTP/1.1 shutdown & HTTP client/CORS:**
   - In `listener/idle.rs`, pin `let notified = state.http2.notified(); notified.as_mut().enable();` before locking `state`, handle the pre-request idle state (`!http1 && !http2_started && active == 0 && !reading`), and avoid leaving `reading = true` stuck after request-body reads while `active > 0` (separate request-body bytes from pipelined request heads or clear `reading` when the request body completes, verified with a keep-alive `POST`-with-body shutdown test).
   - In `http_client.rs`, iterate `headers.get_all(header::CACHE_CONTROL)` in both `cache_no_store` and `cache_max_age`.
   - In `web.rs`, include `Method::HEAD` in `get_cors` and inspect `Allow` on `405` `OPTIONS` preflight responses.
2. **`rs/moq-relay` `cluster::Peer` pinning:**
   - In `cluster/remote.rs`, prevent an unpinned `live.connecting` loop from redialing once pins are active (cancel/disable reconnect on the unpinned leg once the live session drops rather than letting it connect to an unpinned leaf).
   - In `cluster/start.rs`, validate TLS verifier/config directly without opening/closing UDP sockets per peer, skip `own`, and construct `shared_client` lazily or only when an unpinned/shared target exists.
   - *(Note: `doc/bin/relay/cluster.md:157` deliberately documents that API `"fingerprints": []` removes only `DialSource::Api`'s registration while other sources such as `cluster.connect`, handle, or LAN may still dial under their own trust policy; leave that precedence untouched.)*
3. **`rs/moq-stats`:**
   - Update `Keyed::leave` / `Bucketed::contribute_live` so hiding stale unshared paths always marks `changed = true`, and release pinned paths only when a bucket track has deliberately finished or been unlisted (never on transient reader failure; keep `retired_paths_stay_monotonic_while_another_node_is_live` in `rs/moq-stats/src/aggregate/tests.rs:112-121` green). Clean up `produce.rs:1563, 1578`.
4. **`rs/moq-auth` + `js/auth`:**
   - Use `moq_net::Path::new(at)` in `guard.rs:539`, map expired mTLS certs to `Reason::Expired` in `serve.rs:568-571`, reject `Duration::ZERO` policy expiry in `Server::validate`, and enforce scope monotonicity in `SigningKey::withScope` (Rust + JS).
5. **Verification:**
   - Add deterministic unit/integration tests for each bug above (verifying each fails without the fix).
   - Run `just rs fast moq-relay`, `just rs fast moq-stats`, `just rs fast moq-auth`, `just js fast auth`, and `just ci`.

Public API: none (behavior tightening on invalid inputs only). Wire: none.

## Related

- [moq-dev/moq#15105](https://github.com/moq-dev/moq/pull/15105) - introduced `Io::closable()`, HTTP client caching, and CORS middleware changes
- [moq-dev/moq#15089](https://github.com/moq-dev/moq/pull/15089) - introduced multi-fingerprint pinning and live-dial reconciliation
- [moq-dev/moq#15102](https://github.com/moq-dev/moq/pull/15102) - introduced retired-path pruning and prefix bounds in `moq-stats`
- [moq-dev/moq#15103](https://github.com/moq-dev/moq/pull/15103) - introduced `rebase_fixed`, expired mTLS check, and JS auth parity fixes
