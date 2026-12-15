# [S] Configurable per-rung idle linger duration in moq-transcode

## Goal

`moq_transcode::Config` supports an opt-in `pub linger: Duration` (default `Duration::ZERO`), implemented once in the shared live rung loop (`rung::live`) using `kio::clock`, keeping both video and audio rungs encoding across brief subscriber gaps, finishing any open group cleanly on expiry, canceling immediately on retirement, source finish, or broadcast/pipeline close, and disabled whenever `Config::sessions` sets a session budget so idle rungs never starve budgeted sessions.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11996](https://github.com/moq-dev/moq/issues/11996)):
- ✅ Opt-in `pub linger: Duration` (default `Duration::ZERO`) on `moq_transcode::Config` in the shared video+audio live rung loop using `kio::clock`, disabled when `Config::sessions` sets a budget (rejected: video-only linger; keeping linger active under `Config::sessions` budgets; closing in favor of open PR [#11257](https://github.com/moq-dev/moq/pull/11257) warm encoders + decoder pool).

Verified state on `main` (`2f7773b6e6`):
- `rs/moq-transcode/src/config.rs:37-80` defines `#[non_exhaustive] pub struct Config` (deriving `Default`) with `pub sessions: Sessions`; `Sessions::is_set(&self) -> bool` (`rs/moq-transcode/src/config.rs:170-172`) reports whether a session budget is configured.
- `rs/moq-transcode/src/rung.rs:93-136` defines `Rung<M: Media>` and `trait Media` shared by both video (`rung::Video` at `rs/moq-transcode/src/rung.rs:148-158,997-1046`, constructed in `rs/moq-transcode/src/pipeline.rs:299-319`) and audio (`audio::Target` at `rs/moq-transcode/src/audio.rs:89-95` and `rs/moq-transcode/src/audio/codec.rs:508-589`, constructed in `audio::Ladder::follow` at `rs/moq-transcode/src/audio.rs:168-288` and served in `audio::Ladder::serve` at `rs/moq-transcode/src/audio.rs:301-340`). Today `audio::Target` has no access to `Config` or `linger`, and `audio::Target::sessions()` returns `None` (`rs/moq-transcode/src/audio/codec.rs:513-515`).
- `rs/moq-transcode/src/rung.rs:328-376` defines `Want` driving `rung::live` (`rs/moq-transcode/src/rung.rs:406-558`). Without a session budget, `Want` uses aggregate `demand.wanted()` for video (`sessions() == Some(unset)`) and live-edge `reaches_live` subscriptions for audio (`sessions() == None`, so video stays active while a fetch remains whereas audio enters linger once live subscribers leave). Driving linger from `Want` reuses the shared loop for both video and audio today and automatically inherits [A transcode rung live-encodes only for live subscribers](/quest/m4/transcode-live-on-subscribers.md) once `Want`'s non-budgeted demand branch is removed.
- `rs/moq-transcode/src/rung.rs:474-555` (`'session` loop in `rung::live`) currently uses a `leaving: bool` flag set immediately when `want.until(false, edge)` resolves, finishes at most the currently open group (`live.current`), and selects only on `listener.recv()`, `want.until(...)`, and `retire.fired()` (not `ending.fired()` or `rung.broadcast.closed()`).
- `rs/moq-transcode/src/active.rs:127-145,352-382` (`Rendition::frames()`, `Guard::produced()`) already counts every frame written to the output track regardless of active subscribers, so frames encoded during linger are billed/counted automatically.
- Complementary to open PR [#11257](https://github.com/moq-dev/moq/pull/11257) (opt-in NVDEC decoder pool + warm idle encoders), which lowers cold-reopen cost after teardown whereas `linger` avoids tearing down the live encoder and shared source decode across brief subscriber gaps.

Implementation guidance:
- **Config & shared video+audio wiring (`rs/moq-transcode/src/config.rs`, `rs/moq-transcode/src/rung.rs`, `rs/moq-transcode/src/pipeline.rs`, `rs/moq-transcode/src/audio.rs`, `rs/moq-transcode/src/audio/codec.rs`)**:
  - Add `pub linger: Duration` (default `Duration::ZERO`) to `#[non_exhaustive] pub struct Config`.
  - Compute effective linger from `Config` (`if config.sessions.is_set() { Duration::ZERO } else { config.linger }`) and thread it into both video (`pipeline.rs:304`) and audio (`audio.rs:268-273,327`) rungs (for example via a field on `Rung<M>` or a method on `Media`, giving `audio::Target` access to `linger` / effective linger from `config` in `audio::Ladder::follow`). Do **not** derive budget disabling solely from `Media::sessions()`, because `audio::Target::sessions()` returns `None` and would otherwise leave audio lingering under a budgeted `Config::sessions`.
- **Shared linger state machine in `rung::live` (`rs/moq-transcode/src/rung.rs`)**:
  - Replace the bare `leaving: bool` inside `'session` with a single lifecycle enum (e.g., `DemandState::Active`, `DemandState::Lingering(Pin<Box<kio::clock::Sleep>>)`, `DemandState::Leaving`) driven strictly by `Want` (`want.until(...)` and `want.now(edge)`):
    - `Active -> Lingering`: when `want` becomes false and effective `linger > Duration::ZERO`, start a `kio::clock::sleep(linger)` timer (never resetting an already-running timer on subsequent items) and keep encoding incoming source groups normally while lingering.
    - `Lingering -> Active`: if `want` becomes true before the timer expires, cancel the timer and keep the existing live session, encoder, and shared decode feed uninterrupted.
    - `Lingering -> Leaving` (or `Active -> Leaving` when effective `linger.is_zero()`): once the timer expires (or immediately when zero-linger), stop opening new groups; if `live.current.is_some()`, finish the currently open group cleanly at its boundary (including audio's final `Item::Finished` tail flush at `rung.rs:554`) and then exit `'session`; if `live.current.is_none()`, break `'session` immediately so the encoder and feed listener drop promptly.
    - `Leaving -> Active`: preserve existing behavior (`rs/moq-transcode/src/rung.rs:493-498`) so if `want` becomes true while `Leaving` before the currently open group finishes, transition back to `Active` and keep the existing session alive without restarting the encoder or feed.
    - Also handle `!want.now(edge)` after `edge` advances on `Item::Group(sequence)` (`rung.rs:518-525`): transition `Active -> Lingering` when effective `linger > Duration::ZERO` (instead of immediately marking `Leaving`), and keep an existing `Lingering` timer intact.
  - **Immediate cancellation while lingering**: inside `'session`, select on `retire.fired()`, `ending.fired()` (when lingering; note active subscribers on a finishing catalog still read until `Item::Finished` per `rung.rs:108-111`), and `rung.broadcast.closed()` (when lingering, or unconditionally if safe; verify it does not drop buffered source frames when an active subscriber is still draining a finished source track before `Item::Finished`), plus output track close (`want.until(...)` returning `Err(_)`), so retiring, source finish, or broadcast/pipeline close never waits out the linger timer.
- **Verification**:
  - Add deterministic simulated-clock (`kio::clock::Manual`) tests in `rs/moq-transcode/src/rung/test.rs` and `rs/moq-transcode/src/audio/test.rs` (and/or `rs/moq-transcode/src/lib.rs`) covering:
    1. Default `linger = Duration::ZERO`: matches current stop-at-GOP-boundary teardown, including `Leaving -> Active` recovery when demand returns before the currently open group finishes.
    2. Brief subscriber gap `< linger`: encoder and shared decode feed stay open without reopening across group boundaries; resubscribing before expiry cancels the timer and continues cleanly.
    3. Expiry `>= linger`: finishes any open group cleanly (no aborted/truncated group, no new group opened after expiry), drops the encoder and feed listener, and stops advancing `Rendition::frames()`.
    4. Immediate cancellation while lingering on retirement (`retire`), source finish (`Item::Finished` / `ending`), source broadcast close (`broadcast.closed()`), and output track close.
    5. Audio and video parity (both `rung::Video` and `audio::Target` honor `Config::linger`).
    6. Session budget interaction: with `Config::sessions = Sessions::new(...)`, `linger` is disabled (behaves as `Duration::ZERO`) for both video and audio rungs.
  - Run `just api-diff --deny rust` to verify additive-only public API compatibility.

Public API: additive `pub linger: Duration` (default `Duration::ZERO`) on `#[non_exhaustive] moq_transcode::Config` (Rust-only). Wire: none.

## Related

- [A transcode rung live-encodes only for live subscribers](/quest/m4/transcode-live-on-subscribers.md) - removes `Want`'s non-budgeted demand branch, which linger inherits automatically

## Closes

- [#11996](https://github.com/moq-dev/moq/issues/11996)
