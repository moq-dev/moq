# [S] Negotiate qmux-02 alongside qmux-01 on tls://, moq-relay WebSocket, IETF WebSocket, and Kixel links

## Goal

Stop pinning `tls://`, `moq-relay` WebSocket, IETF `moqt-*` WebSocket, and `kixel-00-wip` WebSocket transports exclusively to `qmux-01` across `rs/moq-tokio`, `rs/moq-relay`, and `@moq/net`: support `qmux-02` alongside `qmux-01` (still excluding `qmux-00` for `moqt-*` and Kixel links) so those transports can negotiate `qmux-02` (`RESET_STREAM_AT` reliable reset) with modern peers while falling back cleanly to `qmux-01` with deployed `0.22` peers, and derive IETF ALPN QMux gating from `moq-net` so future `moqt-*` drafts can never silently pair with `qmux-00`.

Non-goals: changing plaintext `tcp://` or `unix://` fixed wire version (`QMux01`, which has no TLS ALPN for out-of-band QMux version negotiation), dropping `qmux-00` fallback for `moq-lite` WebSocket sessions, or changing public APIs.

## Plan

### Verified root causes

1. **`tls://` hardcodes `QMux01` only in `rs/moq-tokio`**:
   - `rs/moq-tokio/src/tcp.rs:19` defines `const WIRE_VERSION: qmux::Version = qmux::Version::QMux01;` and passes `&[WIRE_VERSION]` in `connect_tls` (`tcp.rs:213, 246`) and `Listener::accept_pending` (`tcp.rs:496`).
   - `rs/moq-tokio/src/server.rs:1033` (`TcpTls::new`, backing `Server::tls_acceptor`) likewise builds ALPN bytes exclusively with `qmux::Version::QMux01.prefix()`.
   - Because `qmux::tls::{Client, Server}` (`rs/qmux/src/alpn.rs`) already supports multi-version ALPN negotiation across `qmux-02` and `qmux-01`, pinning `tls://` to `QMux01` unnecessarily prevents `tls://` clients and relay↔relay cluster links from negotiating `qmux-02` (`RESET_STREAM_AT`) and blocks interop with future `qmux-02`-only peers.
2. **`moq-relay`, `moq-tokio`, and `@moq/net` WebSocket subprotocol lists exclude `qmux-02` and duplicate the IETF ALPN list**:
   - `rs/moq-relay/src/websocket.rs:236` sets `const QMUX_VERSIONS: &[qmux::Version] = &[qmux::Version::QMux01, qmux::Version::QMux00];` (excluding `QMux02` for both `moq-lite` and `moqt-*` versioned subprotocol pairs), and `rs/moq-relay/src/websocket.rs:253` hardcodes `qmux::Version::QMux01.prefix()` for `kixel_net::ALPN` links. Because the relay picks the first entry in its own supported list that the client offered, even a client offering `qmux-02.*` is downgraded to `qmux-01.*` against `moq-relay`.
   - `rs/moq-tokio/src/websocket.rs:735-741` hardcodes `const QMUX01_ONLY_ALPNS: &[&str] = &["moqt-18", "moqt-20", "moqt-22", "moqt-23"];` and returns `&[qmux::Version::QMux01]` for both `QMUX01_ONLY_ALPNS` and `LINKS`. Adding a future `moqt-24` draft to `moq-net` would silently slip past this hardcoded array into `&[]` and advertise `qmux-00.moqt-24`.
   - `js/net/src/connection/connect.ts:163` sets `qmux[version.alpn] = "ietf" in version ? "qmux-01" : null;`, pinning IETF WebSocket dials to `"qmux-01"` alone even though `@moq/qmux` `SessionOptions.versions` already accepts `Version[]` (`js/qmux/api/index.api.md:77`).

### Implementation steps

Follow the rollout sequence selected in `## Waiting`:

1. **Negotiate `[QMux02, QMux01]` on `tls://` in `rs/moq-tokio`**:
   - Define `const TLS_WIRE_VERSIONS: &[qmux::Version] = &[qmux::Version::QMux02, qmux::Version::QMux01];` in `rs/moq-tokio/src/tcp.rs` (keeping `const PLAINTEXT_WIRE_VERSION: qmux::Version = qmux::Version::QMux01;` for unencrypted `tcp://`, and leaving `rs/moq-tokio/src/unix.rs:14` on `QMux01`).
   - Update `connect_tls` (if client-side promotion is enabled in this release per `## Waiting`), `Listener::accept_pending` (`rs/moq-tokio/src/tcp.rs`), and `TcpTls::new` (`rs/moq-tokio/src/server.rs:1033`) to emit `{v.prefix()}{alpn}` for each version in `TLS_WIRE_VERSIONS` (`qmux-02.<alpn>` ahead of `qmux-01.<alpn>`), and update `TlsAcceptor` rustdoc comments (`tcp.rs:258, 411`).
2. **Add `qmux-02` to `moq-relay`, `moq-tokio`, and `@moq/net` WebSocket subprotocol lists and remove the hardcoded IETF ALPN list**:
   - In `rs/moq-relay/src/websocket.rs:236-267`, update `QMUX_VERSIONS` to `&[qmux::Version::QMux02, qmux::Version::QMux01, qmux::Version::QMux00]` (bringing `moq-lite` pairs onto `qmux-02` as well, matching `moq-tokio` and `@moq/net`, while keeping the `qmux == QMux00 && !version.is_lite()` guard for `moqt-*`), emit both `qmux-02.{alpn}` and `qmux-01.{alpn}` for `kixel_net::ALPN` when `links` is true, and update its doc comments and unit tests (`rs/moq-relay/src/websocket.rs:308-400`).
   - In `rs/moq-tokio/src/websocket.rs:733-741`, replace `QMUX01_ONLY_ALPNS` with a check driven by `moq_net` (e.g., `moq_net::Version::from_alpn(alpn).is_some_and(|v| !v.is_lite())`) returning `&[qmux::Version::QMux02, qmux::Version::QMux01]` for IETF ALPNs and `LINKS`. (Add a small helper in `moq-net` if needed.)
   - In `js/net/src/connection/connect.ts:150-165`, update `Offer.qmux` to `Record<string, QmuxVersion | QmuxVersion[] | null>` and set `qmux[version.alpn] = "ietf" in version ? ["qmux-02", "qmux-01"] : null;`.
3. **Tests and verification**:
   - Update and add tests in `rs/moq-tokio/src/tcp.rs` (asserting `tls://` negotiates `qmux-02.<alpn>` between updated peers and falls back to `qmux-01.<alpn>` against a `QMux01`-only peer), `rs/moq-relay/src/websocket.rs:308-400`, `rs/moq-tokio/src/websocket.rs` (verifying every IETF ALPN in `moq_net::ALPNS` excludes `qmux-00` and prefers `qmux-02` over `qmux-01`), and `js/net/src/connection/connect.test.ts`.
   - Run `just check`, `just api-diff --deny`, and `just test interop --all`.

Public API: none (or strictly additive helper on `moq_net::Version` if needed). Wire: additive ALPN/subprotocol negotiation (`qmux-02.<alpn>` alongside `qmux-01.<alpn>` on `tls://`, `moq-relay` WebSocket, IETF WebSocket, and Kixel WebSocket; `qmux-01` fallback preserved).

## Waiting

- Maintainer: When should `qmux-02` become the preferred negotiated version on `tls://`, `moq-relay` WebSocket, IETF WebSocket, and Kixel links?
  1. Prefer qmux-02 on both servers and clients in 0.22.x (Recommended) - advertise `[qmux-02, qmux-01]` on both sides in `0.22.x`, keeping `qmux-01` fallback for deployed `0.22` peers (matching how `moq-lite` WebSocket in `moq-tokio` and `@moq/net` already advertises `qmux-02`).
  2. Server-first two-step rollout - accept `qmux-02` on `moq-relay` and `moq-tokio` listeners in `0.22.x` first, then have clients offer `qmux-02` in the next release.
  3. Hold default preference change for 0.23 - only remove the hardcoded `QMUX01_ONLY_ALPNS` list in `0.22.x` and wait until `0.23` to prefer `qmux-02` by default on `tls://`, IETF WebSocket, and Kixel links.

## Related

- [Replace hardcoded version predicates with capability queries](/quest/0.22.x/version-capability-filter.md) - sibling version-capability centralization in `moq-net`
- [Pin versions from one source and align -wip ALPNs](/quest/0.22.x/single-source-pinning-and-wip-alpn.md) - prevents manual version/ALPN list drift
- [Consolidate QMux core](/quest/0.24/qmux-consolidation/core.md) - future QMux architecture work
