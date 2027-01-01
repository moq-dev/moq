# [M] Spike: single thread-per-core accept shell for moq-relay

## Goal

Deliver a measured keep/drop verdict on collapsing `moq-relay`'s three public QUIC listener runtime modes (shared-runtime `moq_tokio::Listener` QUIC, thread-per-core Tokio `moq_tokio::worker::Workers`, and Linux `io_uring` `crate::uring::Workers`) into one uniform thread-per-core QUIC worker shell (`1..N` workers, evaluating retirement of `workers = "shared"` in favor of `workers = 1`) parameterized only by a thin socket-I/O backend over `kuic`'s unified sans-IO driver, while accounting honestly for the shared-runtime `Send` path still needed by stream (`tcp`/`unix`), WebSocket, and `cluster.listen` sessions. On a clear **keep** verdict, land the non-breaking internal `SocketLoop` / unified worker-shell cutover directly in this PR.

Non-goals: modifying or retiring HTTP `/announced`, `/fetch`, or Axum routes in `rs/moq-relay/src/web.rs` (kept separate); breaking `moq-relay` or `moq-tokio` published public APIs or config schema in `0.23.x` (`version.json` `phase = "additive"`); changing wire protocols.

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` rewrite spike audit):

- ✅ Plan as a time-boxed keep/drop evaluation spike in `0.23.x` gated on `quic-sansio-driver.md` (rejected: full cutover epic now; holding in `0.24`).
- ✅ Focus strictly on collapsing the 3 QUIC/accept runtime modes onto `1..N` thread-per-core workers (explicitly evaluating retirement of `workers = "shared"` in favor of `workers = 1`), leaving `web.rs` HTTP routes separate (rejected: bundling `/announced` and `/fetch` retirement into this spike; keeping `workers = "shared"` off the table).

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):

- ✅ On a clear keep verdict with zero public API/config break, land the unified internal worker-shell cutover directly in this PR (deleting the duplicated `uring.rs` / `tokio` accept-shell logic) and file a `0.24` breaking follow-up issue only for retiring `workers = "shared"` (rejected: forbidding prototype merges and forcing a throwaway verdict-only PR).

Note 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): **transitional `0.23.x` simplification only.** `moq-relay`'s handoff/cluster/drain state machines graduate to native Rattle in [relay-handoff-and-cluster.md](/quest/0.24/rattle-relay-and-client-cores/relay-handoff-and-cluster.md) and the full `moq-relay` server binary moves to native Rattle (`io_uring`, `SCM_RIGHTS`, `Landlock`, `rind-c` TLS) in [native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md), retiring this Rust accept shell.

### Problem baseline (verified on `main`)

Even after [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md) consolidates the QUIC/WebTransport protocol core into `rs/kuic`, the public QUIC listener shell in `rs/moq-relay` and `rs/moq-tokio` still maintains three parallel execution paths:

- `Relay` (`rs/moq-relay/src/relay.rs:107-128`, 1,467 LOC) owns `server: moq_tokio::Listener` (which serves public QUIC under `workers = "shared"` and continues running beside QUIC workers for `tcp`/`unix` stream listeners at `relay.rs:996`), `workers: Option<moq_tokio::worker::Workers>` (thread-per-core Tokio QUIC), `uring: Option<crate::uring::Workers>` (`io_uring` QUIC), and `peers: Option<moq_tokio::Listener>` (separate `cluster.listen` mTLS QUIC listener on the shared runtime). WebSocket sessions (`web.rs`/`websocket.rs`) also stay on the shared Tokio runtime.
- `rs/moq-relay/src/uring.rs` (1,515 LOC) duplicates ALPN/WebTransport subprotocol negotiation, `moq_net::Server` handshake, timeout, `reset_secret`, stop signals, and `Send`/`!Send` bridging (`moq_uring::transport::Local`, 277 LOC) beside `rs/moq-tokio/src/worker/group.rs` (906 LOC) and `rs/moq-tokio/src/server.rs` (3,337 LOC).
- Admission/supervision in `rs/moq-relay/src/connection.rs` (`Serving<R>`, 777 LOC) is already generic across `Request::Tokio`, `Request::Link`, and `io_uring` workers, and `handoff.rs` (1,059 LOC) refuses `workers = "shared"`, but `relay.rs`, `uring.rs`, `handoff.rs`, and `shutdown.rs` (1,664 LOC) still carry mode-specific wiring and edge cases (`#14863`, `#14824`, `#14795`, `#14612`, `#14858`).

### What to prototype and measure

1. **Unified `!Send` QUIC worker shell prototype:**
   - Define a thin `SocketLoop` backend seam (`io_uring` on Linux, single-threaded local Tokio/UDP socket loop on non-Linux and fallback) driving `kuic`'s unified sans-IO endpoint/WebTransport core from [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md).
   - Run one shared `!Send` QUIC accept, TLS/ALPN, `Serving<R>` admission, session supervision, `handoff`, and `shutdown` drain pipeline across `1..N` worker threads (1 worker for embedded/dev, `N` `SO_REUSEPORT` workers for production).
   - Keep `tcp`/`unix` stream listeners (`server`), WebSocket sessions (`web.rs`/`websocket.rs`), and `cluster.listen` (`peers`) on the shared Tokio runtime's retained `Send` path (or explicitly evaluate moving `cluster.listen` onto the worker shell too), and account for that retained `Send` path in the net LOC and simplification verdict rather than counting it as deleted.
   - Audit every documented `workers = "shared"` caller before recommending retirement: `moq.pro` / `Relay::builder`, in-process tests, shared-worker handoff opt-out (`#14824`), stream-only relays with no QUIC listener (`settle_workers` in `rs/moq-relay/src/config.rs`), QUIC-LB server ID deployments (`config.rs`), embedders providing a single shared `CidGenerator` (`rs/moq-relay/src/builder.rs`), and non-Linux hosts (macOS/Windows, where `rs/moq-relay/src/runtime.rs` currently documents workers as Linux-only).
2. **Measure before/after:**
   - Net LOC deleted across `rs/moq-relay/src/{relay.rs,uring.rs,handoff.rs,shutdown.rs}`, `rs/moq-tokio/src/worker/`, and `rs/moq-uring/src/transport/local.rs` (explicitly excluding the retained shared-runtime `Send` path for stream/WebSocket/`cluster.listen` sessions).
   - `just bench-runtime` (`video`, `fanout`, and heavy variants) and `just bench-profile instructions` (`chat`, `fanout`, `video`) comparing `workers = 1` vs current `workers = "shared"`, and `workers = auto` (`io_uring` and local-socket) vs current `moq-uring` / `tokio-workers`, reporting instructions/frame and RSS.
   - Verify whether unifying the public QUIC listener onto one `!Send` worker shell simplifies [unboxed-egress.md](/quest/0.23.x/relay-fast-path/unboxed-egress.md) for QUIC egress while keeping `Boxable` fallback on the retained `Send` stream/WebSocket path.
3. **If the prerequisite spike is dropped:**
   - If [quic-sansio-driver.md](/quest/0.23.x/quic-sansio-driver.md) ends in a drop verdict (or lands without a unified sans-IO `kuic` endpoint and WebTransport core), do **not** implement a `SocketLoop` over a nonexistent core or rebuild the rejected driver design. Retire or replan this spike in that verdict PR.
4. **Keep/drop verdict and direct land:**
   - Record a clear **keep** or **drop** verdict (including explicit recommendation on retiring `workers = "shared"` in `0.24` across all audited cases above) in the PR body.
   - **On a keep verdict:** land the non-breaking internal unified `!Send` QUIC worker shell (`SocketLoop`) directly in this PR (deleting duplicated `uring.rs` / `worker/group.rs` handshake/accept plumbing while keeping `workers = "shared"` config compatibility in `0.23.x`), and file a `0.24` breaking follow-up issue only for retiring `workers = "shared"`.
   - **On a drop verdict:** land only the measured verdict (deleting this quest) with no prototype code left behind.

Public API: none (spike). Wire: none.

## Required

- [Spike: unified sans-IO QUIC, HTTP/3 WebTransport, and QMux engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - establishes the unified sans-IO `kuic` endpoint and WebTransport core that the single worker shell drives

## Related

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - benefits from one uniform `!Send` worker pipeline
- [Pre-encoded wire group buffers and concrete unboxed relay egress](/quest/0.23.x/relay-fast-path/unboxed-egress.md) - simplifies when concrete egress targets one worker model

## Hosts

- linux - `io_uring` worker backend and relay runtime benchmarks run on Linux
