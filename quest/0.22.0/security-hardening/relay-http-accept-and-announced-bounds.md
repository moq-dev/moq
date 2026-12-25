# [M] Bound pre-handshake TCP/HTTP/WS accepts per source and stream GET /announced

## Goal

Gate pre-handshake TCP, HTTP, HTTPS, WebSocket, and QMux accepts behind global and per-source (IPv4 or IPv6 `/64`) concurrency budgets in `moq-relay` and `moq-tokio` (excluding upgraded WebSocket sessions and imposing no hard-coded active HTTP cap), and stream `GET /announced` incrementally behind an in-flight concurrency bound so slowloris stalls or pipelined `/announced` bursts cannot exhaust file descriptors, TLS CPU, or heap memory.

Non-goals: changing QUIC handshake admission (already bounded), capping established/upgraded WebSocket sessions inside the HTTP listener, refusing `GET /announced` on large legitimate origins, or breaking `moq-relay` / `moq-tokio` public APIs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` review):
- ✅ Bound pre-handshake accepts only (global `1,024` + per-source IPv4/IPv6-`/64` cap) in `moq-relay` and `moq-tokio`, releasing the permit once TLS + initial HTTP/WS/QMux handshake completes so upgraded WebSocket sessions are excluded and there is no hard-coded `16,384` active socket cap (rejected: hard-coding a `16,384` active socket cap; adding a configurable active non-WebSocket HTTP socket cap in this quest).
- ✅ Stream `GET /announced` incrementally (eliminating 3x heap buffering) + bound concurrent in-flight `/announced` reads with no hard route-count refusal (rejected: refusing responses past `10,000` routes / `4 MiB` or `100,000` routes / `16 MiB`).

Verified state on `main` (`ca356acb19`):
- `rs/moq-relay/src/listener.rs:335-343`: `listener::Http::serve` loops `accept_stream().await` and immediately `tokio::spawn`s a task per TCP socket with no pre-handshake concurrency bound, letting slowloris/stalled TLS/HTTP clients hold sockets for the full 10 s timeout until FDs and memory run out.
- `rs/moq-tokio/src/server.rs:716-733` (standalone WebSocket listener `self.accept` `FuturesUnordered`) and `rs/moq-tokio/src/server.rs:1272-1305` (`spawn_tcp_loop` `JoinSet`) similarly accept and spawn unlimited concurrent pre-handshake tasks.
- `rs/moq-tokio/src/quic/backend.rs:1003` already defines canonical `source_key(ip)` (IPv4 address or IPv6 `/64`) and `PreHandshakeAdmission` for QUIC.
- `rs/moq-relay/src/web.rs:483-485,1132-1163`: `serve_announced` materializes all matching routes from `origin.routes()` into `Vec<Path>`, maps into `Vec<String>`, joins into a third heap `String` (3x memory), and returns with `Cache-Control: private, no-store` with no concurrency limit on pipelined HTTP/2 requests.

Implementation:
- **Global + per-source pre-handshake accept guard (`rs/moq-relay/src/listener.rs`, `rs/moq-tokio/src/server.rs`)**:
  - Share/reuse the `source_key(ip)` (IPv4 canonical address or IPv6 `/64`) + bounded pre-handshake admission pattern from `rs/moq-tokio/src/quic/backend.rs:1003`: enforce both a global pre-handshake cap (`MAX_PRE_HANDSHAKE = 1_024`) and a per-source cap (`MAX_PRE_HANDSHAKE_PER_SOURCE = 32`) so a single host cannot fill the global budget and lock out other clients or `/health` probes.
  - In `rs/moq-relay/src/listener.rs`, acquire a source-scoped pre-handshake permit right after `accept_stream()` (shedding excess sockets before spawning TLS/HTTP work) and release it as soon as TLS + initial HTTP request classification completes (before handing off to upgraded WebSocket sessions or keep-alive serving).
  - In `rs/moq-tokio/src/server.rs`, enforce the same global + per-source pre-handshake guard on the standalone WebSocket accept branch (`ws_accept`) and `spawn_tcp_loop` (plus a global cap on `spawn_unix_loop`), dropping excess pending handshakes before pushing into `self.accept` / `handshakes`.
- **Stream `GET /announced` + bound in-flight concurrency (`rs/moq-relay/src/web.rs`)**:
  - Replace the triple-buffered `Vec<Path>` -> `Vec<String>` -> joined `String` response in `serve_announced` with incremental streaming (`axum::body::Body::from_stream` / bounded chunk buffer writing `\n`-delimited routes directly from the origin snapshot), keeping the exact response text format and placing no hard route-count refusal on large legitimate origins.
  - Gate concurrent in-flight `/announced` reads with a bounded global semaphore **paired with a strict per-source limit** (keyed by canonical IPv4 or IPv6 `/64`, not merely per-connection) and/or release the global snapshot permit once the origin snapshot is taken, returning `503 Service Unavailable` / `429 Too Many Requests` when a source or the global cap is saturated so slow readers opening many connections from one host cannot starve other clients' `/announced` requests.

Verification:
- Deterministic tests in `rs/moq-relay` and `rs/moq-tokio`:
  - A single source IP (or IPv6 `/64`) opening >`MAX_PRE_HANDSHAKE_PER_SOURCE` stalled TCP/TLS connections is shed past its per-source cap while another source IP still completes `/health`, HTTP, WebSocket, and TCP QMux handshakes cleanly.
  - Established/upgraded WebSocket sessions release their pre-handshake permit immediately and do not count against the pre-handshake limit.
  - `GET /announced` streams matching routes identically to before without 3x full-response allocations and bounds concurrent in-flight reads cleanly.
- Run `quest gate cargo test -p moq-tokio -p moq-relay`.

Public API: none. Wire: none.
