# [M] Classify tokio-sync.allow boundaries and migrate core library state in moq-relay, moq-auth, and moq-watch to kio

## Goal

Classify all 113 rows (404 baseline hits on `origin/main` `19fc2e9e`) in `sh/rs/tokio-sync.allow` into explicit boundary kinds (`edge:`, `os-thread:`, `retiring:`, `primitive:`, `debt:`, mirroring `sh/rs/spawn.allow` and `sh/rs/error-branch.allow`, with `sh/rs/scan.py`'s `tokio-sync` header updated to match) so zero unclassified `predates this list:` rows remain, and migrate genuine stateful library `debt:` in `rs/moq-relay`, `rs/moq-auth`, and `rs/moq-watch` onto `kio` with deterministic `#[kio::test]` wakeup, cancellation, ordering, and shutdown tests.

Non-goals:
- Burning all 113 `sh/rs/tokio-sync.allow` files to 0.
- Adding `Semaphore`, `OwnedSemaphorePermit`, or `broadcast` to `rs/kio` (`rs/kio/src/lib.rs` intentionally does not export them).
- Touching retiring `rs/libmoq/src/*` (13 files / 42 hits, retiring per [c-retire.md](/quest/parked/c-retire.md)).
- Rewriting permanent runtime, binding, OS-signal, or OS-thread boundaries already justified in `sh/rs/spawn.allow`.

## Plan

Decided 2026-12-30 (maintainer, [#15032](https://github.com/moq-dev/moq/issues/15032)):
- ✅ Classify permanent `sh/rs/tokio-sync.allow` boundaries alongside `sh/rs/spawn.allow`, skip retiring `rs/libmoq`, do not add `Semaphore`/`broadcast` to `rs/kio`, and convert genuine stateful library `debt:` in `moq-relay`, `moq-auth`, and `moq-watch` onto `kio` with deterministic tests (rejected: burning all 113 `tokio-sync.allow` files to 0 including adding `Semaphore`/`broadcast` to `kio`).

### 1. Classify every row in `sh/rs/tokio-sync.allow` and update `sh/rs/scan.py`

Re-verify exact files and counts on `main`. Update `RATCHETS["tokio-sync"].header` in `sh/rs/scan.py` (so `python3 sh/rs/scan.py --write` preserves the documented taxonomy, updating `sh/rs/scan.test.py` if needed) to document five explicit reason prefixes mirroring `sh/rs/error-branch.allow` and `sh/rs/spawn.allow`:

- `edge:` - runtime, binding, socket, OS-signal, hyper/axum, io_uring, or blocking-pool boundary where external futures/executors own polling (cross-checked against `sh/rs/spawn.allow`, e.g. `moq-tokio` runtime/driver/server/worker edges, `moq-ffi` UniFFI/blocking-pool bridge, `moq-gst` GStreamer-thread bridge, `moq-relay` OS signals / hyper listener / io_uring worker channels, `moq-rtsp/src/fake.rs` `_test` fake server, `moq-shaper` test/bench socket tool).
- `os-thread:` - OS thread or platform media/GPU callback bridge (`oneshot`/`mpsc`/`Notify` bridging synchronous PipeWire, CoreAudio/AVFoundation/ReplayKit/ScreenCaptureKit, WASAPI, Vulkan, or codec worker threads into async Rust in `rs/moq-audio` and `rs/moq-video`).
- `retiring:` - `rs/libmoq/src/*` (13 files / 42 hits, retiring per [c-retire.md](/quest/parked/c-retire.md)).
- `primitive:` - synchronization primitives `rs/kio/src/lib.rs` does not export: `tokio::sync::{Semaphore, OwnedSemaphorePermit, broadcast}` (`rs/moq-tokio/src/quic/backend.rs` and `rs/moq-transcode/src/{audio/codec,config,feed,feed/h264,rung}.rs`).
- `debt:` - genuine stateful library coordination or state-machine `watch`/`oneshot`/`Notify`/`mpsc`/`select!` that belongs on `kio`.

Baseline crate inventory (113 files / 404 hits on `origin/main` `19fc2e9e`):
- Retiring: `libmoq` (13 / 42).
- Primarily `edge:`/`os-thread:`/`primitive:` (audit file-by-file so genuine internal state-machine `select!` files like `moq-audio/src/encode/capture.rs` or `moq-video/src/encode/capture.rs` are marked `debt:` honestly rather than hidden): `moq-video` (14 / 31), `moq-audio` (11 / 19), `moq-ffi` (4 / 51), `moq-gst` (3 / 21), `moq-tokio` (11 / 31, including `quic/backend.rs` `primitive:`), `moq-transcode` (10 / 42, 5 files using `Semaphore`/`OwnedSemaphorePermit`/`broadcast`), `moq-rtsp` (1 / 1), `moq-shaper` (2 / 9).
- Non-core gateways with mixed `edge:`/`debt:` (classify cleanly; do not bulk-convert in this PR): `moq-webrtc` (9 / 23), `moq-srt` (5 / 15), `moq-rtmp` (2 / 19).
- Core stateful library targets migrated in Step 2: `moq-relay` (24 / 87), `moq-auth` (2 / 3), `moq-watch` (2 / 10).

### 2. Migrate genuine stateful library `debt:` in `moq-relay`, `moq-auth`, and `moq-watch` onto `kio`

Follow `rs/AGENTS.md`'s `kio` rules (`poll_*(&kio::Waiter) -> Poll<...>`, `kio::Shared`, `kio::Producer`/`Consumer`, `kio::Watch`, `kio::Queue`, `kio::wait`, `kio::Tasks`, `#[kio::machine]`, never `pin!` inside `kio::wait`):

1. **`rs/moq-relay` (24 files / 87 hits baseline)**:
   - Migrate internal library state/coordination onto `kio`: `shutdown.rs`'s `Trigger`/`Observer` state (replacing `tokio::sync::watch` while keeping `Signals`'s OS-signal `tokio::signal` boundary clearly separated as `edge:`), `auth.rs` & `auth/refresh.rs`, `cache.rs`, `cluster.rs` & `cluster/{beside,config,dial,link,mesh,remote,start,token}.rs`, `connection.rs`, `handoff.rs`, `kixel.rs`, `relay.rs`, `session.rs`, and `supervise.rs`.
   - Keep only genuine runtime/executor/OS-signal/hyper/io_uring boundaries (`listener.rs`, `listener/idle.rs`, `uring.rs`, `web.rs`, `web/rtmp.rs`, and `shutdown.rs`'s OS signals) classified as `edge:` alongside `sh/rs/spawn.allow`, with file-specific justification on every kept row.
2. **`rs/moq-auth` (2 files / 3 hits baseline)**:
   - `rs/moq-auth/src/client.rs` (1 `select!` in `Driver::drive`) and `rs/moq-auth/src/guard.rs` (2 `select!`s).
   - Replace the `select!` loops with `kio::wait` / `kio::Park` (keeping pinned/boxed in-flight HTTP futures outside `kio::wait` and polling them via `waiter.poll_future(fut.as_mut())`), dropping both files from `sh/rs/tokio-sync.allow` (0 hits).
3. **`rs/moq-watch` (2 files / 10 hits baseline)**:
   - `rs/moq-watch/src/media.rs` (6 `select!`s) and `rs/moq-watch/src/video/decode.rs` (4 `select!`s).
   - Both files already hold their state in `kio::Shared` / `kio::Producer` / `kio::Consumer`; replace their `tokio::select!` loops with `kio::wait` / `waiter.poll_future(...)` / `kio::Tasks` so rendition switches, control/viewport updates, decode-ahead waits, and window-end wakeups run under deterministic `kio` polling with 0 hits remaining in `rs/moq-watch`.

### 3. Deterministic behavioral verification & follow-up issues

- For every migrated state machine in `moq-relay`, `moq-auth`, and `moq-watch`, add or verify deterministic `#[kio::test]` tests (plus multi-threaded wakeup coverage where cross-thread producers wake consumers) proving:
  - **Wakeup delivery:** no lost wakeups across state mutations, lock releases, and re-registration.
  - **Cancellation & drop safety:** dropping an in-flight future or waiter releases registrations and does not leak state or wedge siblings.
  - **Ordering & shutdown:** shutdown/drain deadlines, revalidation pushes, and rendition handoffs preserve exact priority and completion ordering.
  - Run tests with `KIO_LOCK_ORDER=1` in debug builds to verify zero lock-order inversions.
- After Step 1 triage and Step 2 migration, inspect any verified remaining `debt:` rows in non-core crates (e.g. `moq-rtmp`, `moq-srt`, `moq-webrtc`, non-primitive `moq-transcode`, or non-OS-thread media encode loops) and file focused follow-up GitHub issues only where `kio` migration has clear behavioral or determinism value (linking them in PR `## Follow-ups`).

### Verification

- `python3 sh/rs/scan.py --write`, `python3 sh/rs/scan.py`, and `python3 -m unittest sh/rs/scan.test.py` (confirming 0 `predates this list:` rows in `sh/rs/tokio-sync.allow` and 0 `debt:` rows in `moq-relay`, `moq-auth`, `moq-watch`)
- `KIO_LOCK_ORDER=1 just rs fast moq-auth`, `KIO_LOCK_ORDER=1 just rs fast moq-relay`, `KIO_LOCK_ORDER=1 just rs fast moq-watch`
- `just ci`

Public API: none. Wire: none.

## Related

- [#15032](https://github.com/moq-dev/moq/issues/15032) - parent tracking issue (closed by the epic `README.md`)
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - retires `rs/libmoq/src/*` (`retiring:` rows in `sh/rs/tokio-sync.allow`)
- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - keeps `rs/moq-auth/src/client.rs` and `guard.rs` hand-written
