# [L] Spike: unified sans-IO QUIC and HTTP/3 WebTransport engine in kuic

## Goal

Implement and evaluate as a spike moving the shared sans-IO QUIC endpoint/connection driver and HTTP/3 WebTransport framing directly into `rs/kuic` (feature-gated `webtransport` module, with zero `tokio`, `io-uring`, or `moq-net` dependencies inside `kuic`) beneath thin `moq-tokio` and `moq-uring` OS socket shells, eliminating the duplicated `quic/{driver,web}` stacks across `moq-tokio` and `moq-uring` while keeping their public APIs intact and enabling runtime-free callers and unboxed concrete relay egress. (QMux protocol state moves to single-source [rattle/qmux](/quest/0.23.x/rattle-qmux/README.md) rather than refactoring `kuic::connection::mux`.) After implementation, evaluate before/after LoC, compile times, `bench-runtime` / `bench-relay` CPU and latency, and API/code clarity to decide whether it is a clear net improvement before landing.

Non-goals: breaking `moq-tokio` or `moq-uring` public APIs (consumed by `moq.pro`, `kixel.ai`, `studio`, `obs`, `code`, `rust2`, and `swole`); changing QUIC, HTTP/3, WebTransport, or QMux wire formats; forcing callers off Tokio; landing without a post-implementation improvement verdict.

## Plan

Decided 2026-10-28 (maintainer, from [kixel-ai/rust2#215](https://github.com/kixel-ai/rust2/pull/215)):

- **Pull, like `moq-net`'s `Driver`s**: the caller feeds received datagrams with source addresses, polls with its `kio::Waiter` on wakes, after datagrams, and at the returned deadline, and drains outgoing datagrams (extending cleanly to caller-owned TX pool buffers / GSO batches for [uring-zero-copy-tx](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md)).

Decided 2026-11-07 (maintainer, `/quest-plan` API shape audit): ✅ this driver is the one shared core, not a third copy: `moq-tokio`'s `quic::driver` and `moq-uring`'s `quic` become thin I/O loops around it so endpoint, connection table, and timer logic exist once (rejected: a third driver mirroring the other two).

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ expand this quest to own the unified sans-IO QUIC endpoint driver + HTTP/3 WebTransport + QMux engine directly inside **`rs/kuic`** (feature-gated `webtransport` / `qmux` modules), superseding `quest/0.24/qmux-consolidation/handles.md` (deleted), and run it as a **spike** whose post-implementation evaluation decides keep vs. drop (rejected: creating a separate `rs/moq-transport` crate; keeping HTTP/3 WebTransport duplicated across `moq-tokio` and `moq-uring`; keeping `qmux-consolidation/handles.md` as a separate async handle refactor).

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit): ✅ reaffirm direct landing on a clear keep verdict (land the unified `kuic` driver and delete the duplicated `moq-tokio`/`moq-uring` driver stacks in this PR rather than discarding the prototype).

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ drop superseded `qmux-kuic-core.md` and decouple this spike from QMux refactoring because [rattle-qmux](/quest/0.23.x/rattle-qmux/README.md) replaces `rs/kuic/src/connection/mux/*` and `js/qmux` with a single-source Rattle QMux core; this spike focuses cleanly on the unified QUIC endpoint driver + HTTP/3 WebTransport core in `rs/kuic`.

Note 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): **transitional `0.23.x` architecture only - `kuic` is NOT staying in Rust.** In `0.24`, `rs/kuic` and its sibling transport crates extract into `moq-dev/kuic` (renamed `moq-dev/web-transport`, `moq-dev/moq#15199`) and rewrite in native Rattle (graduating `kixel-ai/snek`'s `kongest` and `kuic_*` shadow ports plus HTTP/3 WebTransport per [moq-dev/web-transport#755](https://github.com/moq-dev/web-transport/issues/755)–[#757](https://github.com/moq-dev/web-transport/issues/757)). Keep this `0.23.x` sans-IO seam clean so `moq-dev/kuic`'s Rattle `kuic` + `web-transport-proto` rewrite drops directly beneath it.

### Spike scope & evaluation

1. **Unified core in `rs/kuic`**:
   - Own the sans-IO endpoint, connection table, timer wheel, and stream/session poll contracts directly in `rs/kuic`.
   - Move the duplicated HTTP/3 WebTransport session/stream framing (`rs/moq-tokio/src/quic/web/` and `rs/moq-uring/src/quic/web/`) into a single feature-gated `kuic::web` (or `webtransport`) sans-IO module so both QUIC and WebTransport exist once.
   - Keep TLS config building via `moq-crypto` (already a `kuic` dependency) without pulling `moq-tokio`'s `tls` module into `kuic`.
   - Preserve hostile-peer resource bounds (including `moq-tokio`'s per-connection datagram bound so control events always get through).
2. **Runtime-free `transport::poll::Session` adapter & thin OS socket shells**:
   - Because `transport::poll::Session` already lives in `kixel-net` (which depends only on `kio`, with zero `tokio`, `io-uring`, or `moq-net` dependencies), provide the runtime-free `kixel_net::transport::poll::Session` adapter directly on `rs/kuic`'s driver behind an opt-in feature (`transport` / `kixel-net`) so callers with their own event loops (such as `kixel-ai/rust2`'s exporter) can hand `kuic` driver connections straight to `moq-net` / `moq-wire` `Client::connect` and `Server::accept` with no `tokio` or `io-uring` in their dependency tree.
   - Rewire `rs/moq-tokio/src/quic/` and `rs/moq-uring/src/quic/` as thin runtime/socket I/O loops around `kuic`'s driver, WebTransport module, and `poll::Session` adapter without adding a `moq-net` dependency to `kuic`, specifically running a **single-loop per-endpoint I/O pass across connections** in `moq-tokio` (replacing per-connection send tasks) so outgoing transmits across connections drain in one pass and [tokio-sendmmsg-batch](/quest/0.23.x/tokio-sendmmsg-batch.md) can batch them via `sendmmsg` with zero flush-task wait. Do not serialize packet building and encryption onto one core when one endpoint serves a multi-threaded runtime (`workers = "shared"`, the relay default); share only the socket flush there.
   - Verify whether putting the concrete transport core in `rs/kuic` cleanly unblocks concrete unboxed egress in [unboxed-egress](/quest/0.23.x/relay-fast-path/unboxed-egress.md) without Cargo cycles.
3. **Post-implementation evaluation (keep/drop verdict)**:
   - Verify runtime-free callers end-to-end: test the sans-IO `kuic` driver (raw QUIC and WebTransport) implementing `kixel_net::transport::poll::Session` against `moq-tokio`'s server over loopback on simulated time with no `tokio` or `io-uring` in the driver crate's dependency tree.
   - Measure net LoC deleted across `moq-tokio`, `moq-uring`, and `qmux`, warm incremental rebuild scope, `just bench-runtime`, and `just bench-profile instructions` (`chat`, `fanout`, `video` on `io-uring-workers` and `tokio-workers`), including `bench-runtime`'s `tokio-shared` rows.
   - Land only if the unified `kuic` core demonstrates a clear net improvement in simplicity/duplication while meeting the runtime-free `poll::Session` contract without regressing `moq-uring` or `moq-tokio` performance; otherwise record findings and drop/adjust (and if dropped or landed without the prerequisite surface, update or retire [tokio-sendmmsg-batch](/quest/0.23.x/tokio-sendmmsg-batch.md) and [relay-single-worker-shell-spike](/quest/0.23.x/relay-single-worker-shell-spike.md) in the same verdict PR rather than leaving them unblocked with no prerequisite caller/core).

Public API: additive in `rs/kuic` (feature-gated driver, WebTransport, and `kixel_net::transport::poll::Session` adapter modules); no breaking changes to `moq-tokio` or `moq-uring`. Wire: none.

## Related

- [Pre-encoded wire group buffers and concrete unboxed relay egress](/quest/0.23.x/relay-fast-path/unboxed-egress.md) - consumes the concrete `kuic` transport core for unboxed relay egress
- [Zero-copy RX, cached send headers, and caller-owned TX buffers in moq-uring](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md) - pairs with caller-owned TX buffers on the unified driver
