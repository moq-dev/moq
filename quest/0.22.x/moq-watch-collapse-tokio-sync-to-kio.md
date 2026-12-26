# [M] Collapse moq-watch parallel tokio::sync channels onto kio and drop tokio-util

## Goal

Replace the six parallel synchronization primitives bridging `moq-watch`'s `Player` and `Media` driver (`kio::Shared`, two `tokio::sync::watch` channels, `Arc<Mutex<VecDeque<Picture>>>`, `Arc<tokio::sync::Notify>`, and `tokio_util::sync::CancellationToken`), plus the internal `tokio::sync::{watch, oneshot, Mutex, OnceCell, Notify}` plumbing across `rs/moq-watch/src/`, with `kio` primitives (`kio::Shared`, `kio::Producer`/`kio::Consumer`) so `moq-watch` follows `rs/AGENTS.md` ("Libraries use `kio`, never `tokio::sync`") and `REVIEW.md -> State` ("One lock per value"), and remove `tokio-util` and `tokio/sync` from `rs/moq-watch/Cargo.toml`.

Non-goals: any public API or behavioral change on `moq_watch::Player`, `Driver`, or `Config` (`just api-diff --deny` passes); changing playback timing, buffering, or audio mixing semantics.

## Plan

`Player` (`rs/moq-watch/src/player.rs:434-447`) currently talks to its single `Media` driver (`rs/moq-watch/src/media.rs:55-68`) across six independent synchronization objects:

- `shared: Arc<Shared>` (already backed by `kio`)
- `viewport: tokio::sync::watch::Sender<Option<Orientation>>`
- `controls: tokio::sync::watch::Sender<Controls>`
- `video: Arc<Mutex<VecDeque<Picture>>>`
- `drained: Arc<tokio::sync::Notify>`: wakes the video decoder not only when `video::Frames::select` (`rs/moq-watch/src/video/frames.rs:105-138`) drains a queued picture, but also when the receiver buffers encoded media or reaches end (`rs/moq-watch/src/video/decode.rs:433`), when the delay estimate moves (`decode.rs:237`), when a new broadcast identity resets the queue (`media.rs:117`), when the shared audio/video clock moves (`media.rs:1600`), when an audio rendition ends (`media.rs:268`), when a retired audio tail finishes draining (`media.rs:320`), and when the last audio sink goes quiet (`media.rs:791`), waking `video/decode.rs:549,554,602` (including `Step::Wait(None)` and `Step::Next`)
- `stop: tokio_util::sync::CancellationToken`

Inside `rs/moq-watch/src/`, per-rendition management adds `tokio::sync::{OnceCell, watch, oneshot, Mutex, Notify}` in `media.rs`, `audio.rs`, `video/decode.rs`, `video/frames.rs`, and `fake.rs`. Because `kio::Lock` (`rs/kio/src/lock.rs:25-57`) is a plain mutex with no waiter registration, every waited-on state below uses **`kio::Shared`** (`rs/kio/src/shared.rs:8-20`, which wakes parked polls on mutation) or `kio::Producer`/`kio::Consumer`.

Collapse them onto `kio` cleanly:

1. **Unify `Player` <-> `Media` inputs, stop, and video queue + schedule wakeups under `kio`**:
   - Fold `viewport: Option<Orientation>`, `controls: Controls`, and `stopped: bool` into `kio::Producer<Inputs>` / `kio::Consumer<Inputs>` (or inside `kio::Shared`, keeping input writes separate from the decoded frame queue), setting `stopped = true` on `Player::drop` and awaiting it via `kio::wait`.
   - Replace the paired `video: Arc<Mutex<VecDeque<Picture>>>` + `drained: Arc<tokio::sync::Notify>` (`player.rs:440,443`, `media.rs:57,61,117,268,320,349,791,1496,1540,1600`, `video/decode.rs:97,237,433,549,554,602`, `video/frames.rs:11,43,61,105-138`) with a single `kio::Shared<VideoQueue>` holding both `pictures: VecDeque<Picture>` and a monotonic `wake: u64` revision counter.
     - `video::Frames::select` pops from `pictures` and increments `wake` under the same lock (eliminating missed-wakeup gaps).
     - Every existing `notify_one` on `drained`/`changed` (including `decode.rs:433` media arrival/end, `decode.rs:237` delay move, `media.rs:117` queue reset, `media.rs:1600` clock move, `media.rs:268` audio rendition end, `media.rs:320` audio tail drain, and `media.rs:791` last audio sink quiet) becomes a `video.wake()` call incrementing `wake` through `kio::Shared::lock`, so `video/decode.rs:549,554,602` wakes immediately from both timed `Step::Wait(Some(at))` and untimed `Step::Wait(None)`/`Step::Next` waits.
2. **Replace internal `tokio::sync` primitives across `rs/moq-watch/src/`**:
   - In `rs/moq-watch/src/media.rs:90,146,173,344-383,470-490,1373-1375,1504,1545`:
     - Replace per-rendition `Demand::_stop` `tokio::sync::oneshot` (`media.rs:356,486,1373`) with `kio::Producer<bool>` / `kio::Consumer<bool>` (or drop-signalled `kio::Shared<bool>`).
     - Replace per-rendition `delay` `tokio::sync::watch` (`media.rs:344,470,1375,1504,1545`, `rs/moq-watch/src/video/decode.rs:105`, `rs/moq-watch/src/fake.rs:419`) with `kio::Producer<Option<Duration>>` / `kio::Consumer<Option<Duration>>`.
     - Replace `video_clock: Arc<tokio::sync::Mutex<()>>` (`media.rs:173,368-381`) with a `kio::Shared<bool>` lease (polling until `!*in_use` via `kio::wait`, setting `*in_use = true`, and clearing `*in_use = false` via an RAII guard on drop so waiting for the previous video rendition wakes parked switches and composes with cancellation).
     - Replace `device: tokio::sync::OnceCell<_>` (`media.rs:90,146`) with an `Option<O::Speaker>` owned directly by `Media::play` (or a `kio::Shared<Option<O::Speaker>>` if initialized across concurrent arms).
   - In `rs/moq-watch/src/video/decode.rs:264`: replace `let advanced = tokio::sync::Notify::new()` with a `kio::Shared<u64>` revision counter (or fold the decode-buffer wake into a `kio::Shared` guard around `buffers`).
   - In `rs/moq-watch/src/audio.rs:94`: replace `opening: tokio::sync::Mutex<()>` with the same `kio::Shared<bool>` RAII lease guard pattern as `video_clock`.
3. **Trim dependencies and ratchet**:
   - Remove `tokio-util` and the `sync` feature of `tokio` from `rs/moq-watch/Cargo.toml:51-52`.
   - If `sh/rs/tokio_sync.allow` exists when this lands (from `/quest/0.22.x/agent-prose/rust-lint-ratchets.md`), remove `moq-watch` entries from the allowlist.

Verify:

- All `moq-watch` unit, integration, and `swole` playback tests pass, explicitly covering viewport changes, pause/resume/speed/mute controls, audio clock shifts waking a parked video decoder, audio rendition/tail completion, video rendition switches (`video_clock` handoff), and dropping `Player` mid-play.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [Ratchet Rust lint checks](/quest/0.22.x/agent-prose/rust-lint-ratchets.md) - adds shrinking allowlists for `tokio::sync` in library crates
