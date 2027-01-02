# [S] Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)

## Goal

Move the general-purpose transport, runtime, socket, congestion-control, crypto/TLS, and QMux stack (`kio`, `kio-macros`, `js/clock` / `@moq/clock`, `kuic-crypto` split from `moq-crypto`, `kongest`, `kuic-sock`, `kuic`, `kuic-tokio`, `kuic-uring`, `web-transport-kuic`, and `rattle/qmux` + `rs/qmux` + `js/qmux`) out of `moq-dev/moq` into the renamed `moq-dev/kuic` repository (formerly `moq-dev/web-transport`), leaving `moq-dev/moq` consuming published crates and npm packages over a strictly one-way dependency graph (`moq-dev/kuic` -> `moq-dev/moq`).

Non-goals: extracting in `0.23.x` before `rattle-qmux`, `quic-multipath`, `relay-fast-path`, and `quic-sansio-driver` settle in-repo; retiring third-party `web-transport-{quinn,noq,quiche,iroh}` adapters in `moq-dev/kuic`; building heavy standalone high-level builders or example suites in `kuic-tokio` beyond `kuic-crypto` and `web-transport`; tracking ongoing post-extraction `moq-dev/kuic` work as quests in `moq-dev/moq` (tracked via issues in `moq-dev/web-transport` / `moq-dev/kuic`).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan`):

- **Repository**: ✅ rename `moq-dev/web-transport` (284 stars) to `moq-dev/kuic` so existing stars, forks, history, and GitHub redirects carry over and the overlapping QUIC/WebTransport/QMux layers live together (rejected: creating a new separate `moq-dev/kuic` repo; brainstorming first; dropping).
- **Timing**: ✅ execute in `0.24` after `0.23.x` `rattle-qmux`, `quic-multipath`, `relay-fast-path`, and `quic-sansio-driver` finish cleanly in one repo and [kuic-delete-deprecated-mux](/quest/0.24/kuic-delete-deprecated-mux.md) removes `kuic::connection::mux` (rejected: extracting in `0.23.x`; staging early before `rattle-qmux`).
- **Crates moving to `moq-dev/kuic`**:
  - ✅ **`kio` (+ `kio-macros`) and `js/clock` (`@moq/clock`)**: move both into `moq-dev/kuic` (`@moq/clock` has zero runtime dependencies and is part of `@moq/qmux`'s public API) so Rust and JS repo dependencies stay strictly one-way (`moq-dev/kuic` -> `moq-dev/moq`) with zero extra repo overhead (rejected: separate `kio` repo; keeping `kio` or `@moq/clock` in `moq-dev/moq` with a repo-level cycle).
  - ✅ **`kuic-crypto` (renamed from `rs/moq-crypto`)**: move `cpu`, `provider`, `tls`, and `watch` into `moq-dev/kuic`; keep only the `MOQ_CONNECT_TLS_*` / `MOQ_LISTEN_TLS_*` CLI/TOML wrappers in `moq-tokio`, and build `kuic-tokio` and `web-transport-kuic` TLS setup on `kuic-crypto` (rejected: moving generic CLI structs into `kuic-crypto`; keeping `moq-crypto` in `moq` and inlining only `provider.rs`).
  - ✅ **`kongest`, `kuic-sock`, `kuic`, `kuic-tokio`, `kuic-uring`, `web-transport-kuic`, and `rattle/qmux` + `rs/qmux` + `js/qmux`**: move the full transport stack (adding `snek` to `moq-dev/kuic`'s flake for a self-contained `rattle/qmux` with `deps = []` so `rattle/kio` and `rattle/moq_coding` stay in `moq` with zero cross-repo cycle), decoupling `rs/qmux` (and `rs/kuic` if `quic-sansio-driver` adds a `kixel-net` feature) from `kixel-net` onto `web-transport-trait` (with thin `kixel-net` adapters in `moq`), and keeping `kuic` sans-IO with `kuic-tokio` and `kuic-uring` as minimal sibling crates (rejected: keeping `moq-uring` or `qmux` in `moq`; folding Tokio into a default feature of `kuic` or renaming `kuic` to `kuic-proto`; shipping extra high-level builders/examples in `kuic-tokio` beyond `web-transport`).
- **Existing `web-transport` crates**: ✅ add `web-transport-kuic`, switch `web-transport` (router), `web-transport-ffi` (Python/Kotlin/Swift), and `web-transport-node` (`@moq/web-transport`) from Quinn to `kuic` + `kuic-crypto`, delete the dead v0.7 `rs/qmux`, `js/qmux`, and `js/web-socket-stream` copies, and keep `web-transport-{quinn,noq,quiche,iroh}` as optional crates (rejected: dropping third-party adapters; keeping router/FFI/Node on Quinn).
- **Alignment with full native Rattle exit (`#15203`, `moq-dev/web-transport#755–#757`)**: ✅ keep `kuic-tokio`, `kuic-uring`, and `web-transport-kuic` strictly minimal decoupling seams (zero throwaway heavy Rust abstractions) so ownership hands off cleanly to `moq-dev/kuic`, where `kio`, `kongest`, `kuic-sock`, `kuic`, `kuic-uring`, and `kuic-crypto` rewrite into native Rattle (`moq-dev/web-transport#755–#757`), and complete [ws-sansio-framer.md](/quest/0.24/stream-transports/ws-sansio-framer.md) before extraction deletes `rattle/qmux` and `rs/qmux`.

Cross-repository work is filed in `moq-dev/web-transport` (to be renamed `moq-dev/kuic`):

- [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752): rename repo to `moq-dev/kuic` and import the crates, `rattle/qmux`, proofs, fuzzers, and benches.
- [moq-dev/web-transport#753](https://github.com/moq-dev/web-transport/issues/753): publish minimal general-purpose `kuic-tokio` and `kuic-uring` async QUIC adapters built on `kuic-crypto`.
- [moq-dev/web-transport#754](https://github.com/moq-dev/web-transport/issues/754): add `web-transport-kuic` and switch `web-transport` router, FFI, and Node from Quinn to `kuic`.

This README's own final task, once all children merge:

1. **Delete extracted crate, Rattle, JS, and benchmark directories from `moq-dev/moq`**: remove `rs/kio/`, `rs/kongest/`, `rs/kuic/`, `rs/kuic-sock/`, `rs/moq-crypto/`, `rs/qmux/`, `rattle/qmux/`, `js/clock/`, `js/qmux/`, `vectors/protocol/qmux.json`, `bench/kuic/`, and `bench/cc-sim/` (keeping `rs/moq-uring/` only if a thin `moq-net` wrapper crate remains, or deleting it if folded into `moq-relay`/`moq-tokio`).
2. **Prune stale CI, tooling, and manifest entries in `moq-dev/moq`**:
   - Remove the deleted workspace members from root `Cargo.toml`, `rs/workspace-features/Cargo.toml`, `package.json` (`js/clock`, `js/qmux`), `version.json` (`groups.rust.{kio,kuic}`, `exemptions.rust` `qmux`, `exemptions.npm` `@moq/qmux`), and regenerate `rs/workspace-hack`.
   - Remove extracted standalone lock entries from `quest.toml` (`bench/cc-sim/Cargo.lock`, `rs/kio/verify/Cargo.lock`, `rs/kongest/verify/Cargo.lock`).
   - Remove `kuic`-specific hooks from `sh/rs/frame-drop.sh`, `sh/rs/select.sh` (`KUIC_TEST_MAX_PATHS=4` and `frame-drop`), `sh/rs/instructions.sh` (`kuic` rows), `sh/rs/miri.sh`, and `justfile` / `rs/justfile` (`bench-kuic`, `cc-sim`), plus their unit tests in `sh/rs/select.test.py`.
3. **Migrate remaining `kuic` / `kongest` / `kuic-sock` / `kio` quests to `moq-dev/kuic`**: for any still-open quests in `quest/0.23.x/`, `quest/0.24/`, or `quest/parked/` that own code exclusively in `moq-dev/kuic` (such as [vendor-sync/quinn](/quest/0.24/vendor-sync/quinn.md), [vendor-sync/scream](/quest/0.24/vendor-sync/scream.md), `0.23.x/kuic-handshake-pto-backoff-cap.md`, `0.24/kongest-kbr-sparse-first-packet-loss.md`, `0.24/kongest-kbr-propagation-rtt-rise.md`, `kuic-quiesce.md`, `kuic-datagram-schedule.md`, `bbr3-probe-burst-estimate.md`, `kongest-kbr-bulk-drop-tail.md`, `kio-decidable-wait-keys.md`), file issues in `moq-dev/kuic` and delete the superseded quest files from `moq-dev/moq`. For mixed transport+relay quests such as `0.23.x/relay-idle-connection-ram.md`, transfer *only* their `qmux`/`kuic` steps to `moq-dev/kuic` and retain their relay-owned work (such as `moq-relay::session::Registry` and `#10327` join-CPU measurement) in `moq-dev/moq`.
4. **Update docs and verify**: update `doc/setup/repository.md`, `README.md`, `AGENTS.md`, and `rs/AGENTS.md` to reference `moq-dev/kuic` as the upstream repository for `kio`, `kuic-*`, `kongest`, `web-transport-*`, and `qmux`; run `just ci`, `just test interop --changed origin/main`, `just quest check`, and `just md check`.

Public API: none (cutover PR handles crate replacements). Wire: none.

## Required

- [Consolidate QMux onto a single-source Rattle core](/quest/0.23.x/rattle-qmux/README.md) - finishes the `rattle/qmux` core, Rust/JS cutovers, and verification before `0.24` extraction starts
- [Spike: unified sans-IO QUIC and HTTP/3 WebTransport engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - settles whether `rs/kuic` owns the shared sans-IO driver + HTTP/3 WebTransport core before splitting `moq-tokio` and `moq-uring`
- [RFC 10069 QUIC multipath](/quest/0.23.x/quic-multipath/README.md) - finishes in-repo `kuic`/`kuic-sock`/`moq-uring` multipath changes before extraction
- [Relay fast path](/quest/0.23.x/relay-fast-path/README.md) - finishes in-repo `kuic`/`moq-tokio`/`moq-uring` fast-path changes before extraction
- [Replace tungstenite with a native Rattle sans-IO RFC 6455 framer in qmux](/quest/0.24/stream-transports/ws-sansio-framer.md) - lands the Rattle RFC 6455 framer in `rattle/qmux`/`rs/qmux` before extraction deletes them from `moq-dev/moq`

## Related

- [Repository layout, tooling, and boundary cleanup](/quest/0.24/repo-layout/README.md) - broader repository boundary cleanup
- [Delete deprecated kuic::connection::mux module after rattle/qmux cutover](/quest/0.24/kuic-delete-deprecated-mux.md) - prerequisite mux removal before `decouple-crypto-and-qmux`
- [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752) - cross-repo rename and crate import tracking
- [moq-dev/web-transport#753](https://github.com/moq-dev/web-transport/issues/753) - cross-repo `kuic-tokio` and `kuic-uring` tracking
- [moq-dev/web-transport#754](https://github.com/moq-dev/web-transport/issues/754) - cross-repo `web-transport-kuic` and router/FFI/Node switch tracking
- [moq-dev/web-transport#755](https://github.com/moq-dev/web-transport/issues/755) - native Rattle `kongest`, `kuic`, and HTTP/3 WebTransport rewrite in `moq-dev/kuic`
- [moq-dev/web-transport#756](https://github.com/moq-dev/web-transport/issues/756) - native Rattle `kuic-sock`, `kio`, `kuic-uring`, and `web-transport` FFI/Node rewrite in `moq-dev/kuic`
- [moq-dev/web-transport#757](https://github.com/moq-dev/web-transport/issues/757) - native Rattle `kuic-crypto` policy core + `kixel-ai/rind` boundary in `moq-dev/kuic`
