# [S] Cap IPv6 /48 aggregate share in source::Limit

## Goal

Bound unfinished TCP/HTTP/WS/QMux handshakes and concurrent `GET /announced` reads per IPv6 `/48` aggregate inside `moq_tokio::source::Limit` (introduced by [relay-http-accept-and-announced-bounds.md](/quest/0.22.0/security-hardening/relay-http-accept-and-announced-bounds.md)), so a single host with a routed IPv6 `/48` spreading idle connections across many `/64` prefixes cannot fill a listener's total budget and lock out other clients, `/health`, `/ready`, or `/announced`.

Boundaries and non-goals: no handshake cancellation or eviction, no public API or wire changes, `moq-uring` is unaffected (it has no TCP listener; `rs/moq-uring/src/` contains only UDP/QUIC), and public QUIC `Backlog` (`rs/moq-tokio/src/quic/backend.rs:948`) remains intentionally excluded per [relay-http-accept-and-announced-bounds.md](/quest/0.22.0/security-hardening/relay-http-accept-and-announced-bounds.md).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14208](https://github.com/moq-dev/moq/issues/14208)):
- ✅ Count each IPv6 permit inside `moq_tokio::source::Limit` against **both** its `/64` and a fixed `/48` share (e.g., `128` unfinished TCP handshakes and `64` concurrent `/announced` reads per `/48`, alongside `1,024` total / `32` per `/64` for handshakes and `256` total / `32` per `/64` for `/announced`), with no cancellation/eviction and no public API or wire change (rejected: adding cancellation/eviction permits to `source::Limit` as in [rtmp-heaviest-source-pending-eviction.md](/quest/0.22.0/security-hardening/rtmp-heaviest-source-pending-eviction.md)).

Verified state on `origin/main` (`476f2aeecf`):
- `rs/moq-relay/src/listener.rs:81` defaults HTTP `Server` timeouts to `moq_net::server::DEFAULT_TIMEOUT` (`30` s, defined at `rs/moq-net/src/server.rs:24`), with TLS handshake timeout `demux::TLS_HANDSHAKE` (`rs/moq-relay/src/listener.rs:154`).
- `rs/moq-relay/src/listener.rs:319-364` (`Http::serve`) and `rs/moq-relay/src/listener.rs:385-417` (`Listener::accept_stream`) accept TCP connections; [relay-http-accept-and-announced-bounds.md](/quest/0.22.0/security-hardening/relay-http-accept-and-announced-bounds.md) (in draft [moq-dev/moq#14190](https://github.com/moq-dev/moq/pull/14190)) introduces `moq_tokio::source::Limit` capping unfinished handshakes at `1,024` total / `32` per source (IPv4 address or IPv6 `/64`) and concurrent `/announced` reads at `256` total / `32` per source.
- One routed IPv6 `/48` contains `65,536` `/64` prefixes, so `32` prefixes holding `32` idle connections each fill the `1,024` listener total (and `8` prefixes fill the `256` `/announced` total) until the accept timeout expires, closing every other client at accept.
- `rs/moq-uring/src/` has no TCP listener and is unaffected; public QUIC `Backlog` (`rs/moq-tokio/src/quic/backend.rs:948`) is intentionally excluded per [relay-http-accept-and-announced-bounds.md](/quest/0.22.0/security-hardening/relay-http-accept-and-announced-bounds.md).

### Implementation

- Extend `moq_tokio::source::Limit` (from [relay-http-accept-and-announced-bounds.md](/quest/0.22.0/security-hardening/relay-http-accept-and-announced-bounds.md)) so each IPv6 permit counts against both its `/64` key and its `/48` aggregate key:
  - Add an IPv6 `/48` prefix key helper (top 48 bits of the IPv6 address; IPv4 addresses only use the per-source map).
  - Under the existing lock in `enter`, check the global cap, the per-source (`/64`) cap, and the `/48` aggregate cap before admitting an IPv6 address; on permit drop, decrement both maps and remove zero entries so map size stays bounded by the global cap.
  - Apply fixed `/48` shares at the call sites: `128` per `/48` for unfinished TCP/HTTP/WS/QMux handshakes (`1,024` total / `32` per `/64`) and `64` per `/48` for concurrent `GET /announced` reads (`256` total / `32` per `/64`).
  - Keep total-only limits (without per-source shares) unchanged for Unix/internal/opt-out listeners.

### Remaining limit

- Multiple distinct IPv6 `/48`s (e.g., `8` `/48`s for handshakes or `4` `/48`s for `/announced`) or `32` distinct IPv4 addresses can still fill a listener's total budget; public QUIC `Backlog` (`rs/moq-tokio/src/quic/backend.rs:948`) is intentionally excluded.

### Verification

- Deterministic tests in `rs/moq-tokio` and `rs/moq-relay`:
  - One IPv6 `/48` spread across many `/64`s is refused at its `/48` share (`128` for handshakes, `64` for `/announced`) while another IPv6 `/48` and an IPv4 client are still admitted, for both the handshake limit and the `/announced` limit.
  - Dropping permits releases both `/64` and `/48` slots cleanly with no leaked entries.
- Run `quest gate cargo test -p moq-tokio -p moq-relay`.

Public API: none. Wire: none.

## Required

- [Bound pre-handshake TCP/HTTP/WS accepts per source and stream GET /announced](/quest/0.22.0/security-hardening/relay-http-accept-and-announced-bounds.md) - introduces `moq_tokio::source::Limit` and wires it into TCP listeners and `GET /announced`

## Closes

- [#14208](https://github.com/moq-dev/moq/issues/14208)
