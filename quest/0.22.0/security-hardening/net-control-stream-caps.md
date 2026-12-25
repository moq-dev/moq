# [M] Cap per-session AUTH and PROBE streams and share legacy discovery cursors in moq-net, @moq/net, and moq-relay

## Goal

Bound concurrent in-band `AUTH` streams/credentials and `PROBE` streams per session with fixed internal limits, and share `OriginState` cursors across duplicate prefixes while bounding total legacy `ANNOUNCE_REQUEST` (`lite-01..06`) and IETF `SUBSCRIBE_NAMESPACE` streams across Rust (`moq-net`, `moq-relay`) and JS (`@moq/net`), eliminating task/HTTP revalidation floods, duplicate-cursor origin OOM/lock stalls, and $O(N^2)$ CPU amplification without breaking shipped `lite-06` clients.

Non-goals: adding new public fields to `moq_net::session::Limits` or `moq-relay` CLI/TOML config, changing frozen wire formats, or altering `kixel-net` (already bounded).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`): ✅ enforce fixed internal protocol caps with zero new public config surface (`AUTH` active credentials/streams capped at 32 with per-session token deduplication, `PROBE` capped at 1 replacing any prior probe stream, and legacy `ANNOUNCE_REQUEST` / IETF `SUBSCRIBE_NAMESPACE` sharing one `OriginState` cursor per `(session, prefix)` with a generous per-session stream ceiling well above real use) mirrored identically across Rust and JS (rejected: exposing configurable fields on `moq_net::session::Limits` and `moq-relay` CLI/TOML).

Verified state on `main` (`ca356acb19`):
- `rs/moq-net/src/lite/publisher/control.rs:461-513` accepts unlimited concurrent `ControlType::Auth`, `ControlType::Announce` (`lite-01..06`), and `ControlType::Probe` streams per session (bounded only by QUIC `DEFAULT_MAX_STREAMS = 10,000`), and `rs/moq-net/src/lite/publisher/announce.rs:93` calls `Shared::clear_peer_target` (`rs/moq-net/src/lite/publisher/control.rs:135-163`), scanning all probe streams under a synchronous `std::sync::Mutex` ($O(N^2)$ on close/churn).
- `rs/moq-net/src/ietf/publisher/subscribe.rs:2533-2576` and `rs/moq-net/src/ietf/publisher/advertise.rs:165-174,625` allow unlimited concurrent `SubscribeNamespace` streams, each allocating an independent `OriginState` cursor (`rs/moq-net/src/model/origin/state.rs:216-220`) that clones all matching `RouteMeta` entries and is traversed under the global origin lock on every announce/unannounce.
- Shipped `lite-01..06` clients open one `ANNOUNCE_REQUEST` per watched prefix, including one per `request(path)` (`js/net/src/connection/forward.ts:55-57,209`; `rs/moq-net/src/lite/subscriber/driver.rs:198`), and JS `wireRoutes` does not deduplicate direct readers on those versions (`js/net/src/lite/subscriber.ts:661-681`). A small cap (like 32) or rejecting duplicate prefixes would break shipped `lite-06` clients watching large rooms or opening two `connection.announced("")` readers (`forward.ts` downgrades the whole JS session; `rs/moq-net/src/lite/subscriber/announce.rs:71-73` ends the Rust session on any `AnnouncePrefix` error).
- `rs/moq-relay/src/auth.rs:116` (`VERIFICATIONS = 128`) bounds only in-flight verifications; `rs/moq-relay/src/auth/refresh.rs:311-494` places no cap on total live `self.credentials` or empty-token reissue streams (`held.issued`), does not deduplicate re-presented identical tokens, spawns one `moq_auth::Client::attach` background revalidation task (`rs/moq-auth/src/client.rs:154,534`) per admitted stream, and scans all `self.credentials` in `Refresh::authorize()` on every admit/withdrawal ($O(K^2)$).
- `js/net/src/lite/connection.ts:603-656` and `js/net/src/ietf/connection.ts:588-591` have the same missing per-session caps for `StreamId.Auth`, `StreamId.Announce`, `StreamId.Probe`, and `SubscribeNamespace`.

Implementation:
- **Cap `AUTH` streams and credentials (Rust & JS + relay `Refresh`)**:
  - In `rs/moq-net/src/lite/publisher/control.rs` and `js/net/src/lite/connection.ts`, enforce a fixed per-session limit of 32 concurrent active `ControlType::Auth` / `StreamId.Auth` streams (refusing excess streams past the cap with `SessionError::TooManyRequests` / stream reset, or protocol violation matching `kixel-net/src/link/auth.rs:444-447`).
  - In `rs/moq-relay/src/auth/refresh.rs`, enforce the same cap (32) on `self.credentials.len()` and bound empty-token reissue waiters (`held.issued`, at most 1 active empty reissue stream per connection credential). Deduplicate identical active tokens on the same session so re-presenting an already-held JWT does not spawn another `Client::attach` revalidation task or grow `self.credentials`.
- **Share cursors and cap legacy `ANNOUNCE_REQUEST` (`lite-01..06`) & IETF `SUBSCRIBE_NAMESPACE` (Rust & JS)**:
  - Share a single `OriginState` cursor (or fanout subscription entry) per `(session, prefix)` across concurrent legacy `ANNOUNCE_REQUEST` / `SUBSCRIBE_NAMESPACE` streams for the same prefix, releasing the shared cursor when its last watching stream closes. Duplicate prefixes remain valid for shipped `lite-01..06` clients while costing only one origin cursor and one route snapshot per distinct prefix.
  - Size the fixed per-session cap on concurrent legacy discovery streams well above real rooms: `1,024` (matching the relay's `limits.client.announces = 1000` default in `rs/moq-relay/src/limits.rs:31`). When a peer exceeds `1,024` concurrent discovery streams, reset the excess stream with `StreamError::NotSupported` / `TooManyRequests` (documenting that a hostile or extreme `lite-06` peer hitting >1,024 simultaneous streams sees that stream reset, which `lite-06` Rust clients treat as session end and JS clients downgrade on).
- **Cap `PROBE` streams to 1 per session (Rust & JS)**:
  - In `rs/moq-net/src/lite/publisher/control.rs` and `js/net/src/lite/connection.ts`, allow at most 1 active `PROBE` stream per session, cancelling/replacing any prior `PROBE` stream (matching `rs/kixel-net/src/link/probe.rs:84-94`) and simplifying `Shared`'s peer target storage to a single active probe entry so `clear_peer_target` is $O(1)$ with no map scan.

Verification:
- Unit/integration tests in `rs/moq-net`, `rs/moq-relay`, and `js/net`:
  - Opening >32 concurrent `AUTH` streams fails past the cap; re-attaching the same valid JWT on one `moq-relay` session spawns no duplicate revalidation task; flooding empty reissue streams is bounded.
  - Opening multiple `ANNOUNCE_REQUEST` (`lite-06`) or `SUBSCRIBE_NAMESPACE` (IETF) streams on the same prefix succeeds (preserving shipped `lite-06` clients) while sharing one underlying origin cursor; opening >1,024 concurrent discovery streams resets the 1,025th stream, and closing an active stream frees its slot.
  - Opening a second `PROBE` stream replaces/closes the first so active probe state stays at 1.
- Run `quest gate cargo test -p moq-net -p moq-relay`, `quest gate just js test`, and `quest gate just test interop --all`.

Public API: none. Wire: none (per-session resource limits only).

## Related

- [Index moq auth serve sessions in O(1) and deduplicate attached tokens](/quest/0.22.0/security-hardening/auth-serve-session-index.md) - eliminates the auth-server half of token-attach amplification
- [Guard AnnounceStream open stall, bound outbox, and drain open.ts on close](/quest/0.22.0/js-net-announce-stream-and-open-teardown.md) - companion JS `lite-07` AnnounceStream bounds
- [Open independent lite-08 watches on shared announcement streams](/quest/0.23/announce-watches.md) - `lite-08` watch bounds
