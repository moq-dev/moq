# [M] Collapse moq-watch parallel tokio::sync channels onto kio and drop tokio-util

## Goal

Replace the six parallel synchronization primitives bridging `moq-watch`'s `Player` and `Media` driver (`kio::Shared`, two `tokio::sync::watch` channels, `Arc<Mutex<VecDeque<Picture>>>`, `Arc<tokio::sync::Notify>`, and `tokio_util::sync::CancellationToken`), plus the internal `tokio::sync::{watch, oneshot, Mutex, OnceCell}` plumbing inside `media.rs`, with `kio` primitives so `moq-watch` follows `rs/AGENTS.md` ("Libraries use `kio`, never `tokio::sync`") and `REVIEW.md -> State` ("One lock per value"), and remove `tokio-util` and `tokio/sync` from `rs/moq-watch/Cargo.toml`.

Non-goals: any public API or behavioral change on `moq_watch::Player`, `Driver`, or `Config` (`just api-diff --deny` passes); changing playback timing, buffering, or audio mixing semantics.

## Plan

`Player` (`rs/moq-watch/src/player.rs:434-447`) currently talks to its single `Media` driver (`rs/moq-watch/src/media.rs:55-68`) across six independent synchronization objects:

- `shared: Arc<Shared>` (already backed by `kio`)
- `viewport: tokio::sync::watch::Sender<Option<Orientation>>`
- `controls: tokio::sync::watch::Sender<Controls>`
- `video: Arc<Mutex<VecDeque<Picture>>>`
- `drained: Arc<tokio::sync::Notify>`
- `stop: tokio_util::sync::CancellationToken`

Inside `rs/moq-watch/src/media.rs:90,173,356-383`, per-rendition management adds four more `tokio::sync` primitives: `tokio::sync::OnceCell` for the audio device, `tokio::sync::watch` for rendition delay updates, `tokio::sync::oneshot` for rendition stop signals, and `tokio::sync::Mutex<()>` for `video_clock` handoff. This scatters wakeups across unrelated locks and keeps `moq-watch` pinned to both `tokio/sync` and `tokio-util`.

Collapse them onto `kio` cleanly:

1. **Unify `Player` ↔ `Media` state under `kio`**:
   - Fold `viewport: Option<Orientation>`, `controls: Controls`, and `stopped: bool` into `kio::Producer` / `kio::Shared` (either inside the existing `Shared` state lock alongside status/revision or in one `kio::Producer<Inputs>` paired with `Shared`, keeping read/write lock contention separate from decoded video frames).
   - Replace the paired `video: Arc<Mutex<VecDeque<Picture>>>` + `drained: Arc<tokio::sync::Notify>` (`player.rs:440,443`, `media.rs:57,61,349`) with a single `kio::Lock<VecDeque<Picture>>` (or a small `VideoQueue` wrapped in `kio::Lock`, waking via `kio::Waiter` when `Player::take_picture` drains a slot) so queue mutation and drain notification share one lock with zero missed-wakeup window.
   - Replace `stop: tokio_util::sync::CancellationToken` (`player.rs:446`, `media.rs:67,96`) with setting `stopped = true` on the `kio` state (and triggering on `Player::drop`), awaited via `kio::wait`.
2. **Replace internal `tokio::sync` primitives across `rs/moq-watch/src/`**:
   - In `rs/moq-watch/src/media.rs:90,146,173,344-383,470-490,1373-1375,1496-1545`:
     - Replace per-rendition `Demand::_stop` `tokio::sync::oneshot` (`media.rs:356,486,1373`) with a `kio::Producer<bool>` / `kio::Consumer<bool>` (or drop-signalled `kio::Lock<bool>`).
     - Replace per-rendition `delay` `tokio::sync::watch` (`media.rs:344,470,1375,1504,1545`, `rs/moq-watch/src/video/decode.rs:105`, `rs/moq-watch/src/fake.rs:419`) with `kio::Producer<Option<Duration>>` / `kio::Consumer<Option<Duration>>`.
     - Replace `video_clock: Arc<tokio::sync::Mutex<()>>` (`media.rs:173,368-381`) with a `kio::Lock<bool>` lease (acquiring via `kio::wait` while `in_use`, releasing via an RAII guard on drop) so waiting for the previous video rendition to exit composes directly with `kio::wait` cancellation.
     - Replace `device: tokio::sync::OnceCell<_>` (`media.rs:90,146`) with an `Option<O::Speaker>` owned directly by `Media::play` (or a `kio::Lock<Option<O::Speaker>>` if initialized across concurrent arms).
   - In `rs/moq-watch/src/video/decode.rs:97,264` and `rs/moq-watch/src/video/frames.rs:11,43,61`: replace `changed`/`drained`/`advanced` `tokio::sync::Notify` handles with `kio::Lock` / `kio::Waiter` wakeups.
   - In `rs/moq-watch/src/audio.rs:94`: replace `opening: tokio::sync::Mutex<()>` with a `kio::Lock<bool>` lease guard (same pattern as `video_clock`).
3. **Trim dependencies and ratchet**:
   - Remove `tokio-util` and the `sync` feature of `tokio` from `rs/moq-watch/Cargo.toml:51-52`.
   - If `sh/rs/tokio_sync.allow` exists when this lands (from `/quest/0.22.x/agent-prose/rust-lint-ratchets.md`), remove `moq-watch` entries from the allowlist.

Verify:

- All `moq-watch` unit, integration, and `swole` playback tests pass (including viewport changes, pause/resume/speed/mute controls, rendition switching, and dropping `Player` mid-play).
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [Ratchet Rust lint checks](/quest/0.22.x/agent-prose/rust-lint-ratchets.md) - adds shrinking allowlists for `tokio::sync` in library crates
- [Replace panicking Writing deref and tokio::sync Retire in moq-transcode](/quest/0.22.x/transcode-writing-enum-and-kio-retire.md) - parallel `tokio::sync` -> `kio` cleanup in `moq-transcode`
