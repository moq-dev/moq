# [S] Prove moq-gst sink generation turnover and terminal messages with klaw

## Goal

Factor the pure generation, stage, and EOS-gate transition logic out of `rs/moq-gst/src/sink/{session,imp}.rs` so production and `klaw` drive the exact same Rust transitions, and exhaustively verify bounded two-generation histories (EOS, session failure, `PLAYING` entry/exit, linger completion, flush/restart, deferred unlocked bus posting in `post_current`, and stop) in `cargo nextest`, proving that the first terminal outcome sticks, no stale completion closes or posts for a replacement generation, and a still-current clean generation posts EOS exactly once when playing and drained, with reachability witnesses for both event orders and a negative control that drops the generation guard.

Non-goals: modeling GStreamer pad scheduling, media negotiation/encoding, or real GLib bus dispatch (covered by `rs/moq-gst/tests/` and `rs/moq-gst/src/sink/imp/test.rs`); rewriting `rs/moq-gst` in native Rattle (tracked in [ffi-pure-rattle-and-gst-plugin.md](/quest/parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md)); adding standalone `.tla` specs.

## Plan

Imported 2027-01-01 from [moq-dev/moq#15196](https://github.com/moq-dev/moq/issues/15196).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15196`) and promoted 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ keep `[S]` directly in `quest/0.24/` (retiring the former `kla-non-core/` epic after `transcode-lifecycle.md` moved to `0.24/rattle-media/transcode-core.md`) so production and `klaw` share one pure Rust state-transition core for `moq-gst`'s sink generation lifecycle until `parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md`.

### Verified locations on `origin/main`

- `rs/moq-gst/src/sink/session.rs:174-230, 513-522`: `Completion`, `CompletionState` (`finish`/`fail`/`take` CAS choosing the first terminal outcome), `CompletionHandle`, and the terminal session-failure callback (`status.set(ConnectionStatus::Failed, None)` -> `fail_session` -> `publish_finished`).
- `rs/moq-gst/src/sink/imp.rs:76-260`: `State`, `Generation`, `Stage` (`Open`, `Finalizing`, `Lingering`, `Closed`, `Posted`, `Failed`), `Control` (`live`, `admissions`, `playing`), `claim_eos`, `Posted`, and `MessageKind`.
- `rs/moq-gst/src/sink/imp.rs:639-684, 749-810`: `change_state` (`ReadyToPaused`, `PausedToPlaying`, `PlayingToPaused`, `PausedToReady`) and `stop_session`.
- `rs/moq-gst/src/sink/imp.rs:1182-1302, 1319-1544`: `maybe_finish_locked`, `linger_locked`, `restart_locked`, `drained`, `enter_playing`, `leave_playing`, `fail_session`, `post_current`, and `linger_task`.
- `rs/moq-gst/Cargo.toml:38-53`: `[dev-dependencies]` (add `klaw = { workspace = true }` so production builds carry no `klaw` dependency).

### Steps

1. **Extract the pure generation/stage/EOS-gate transition core:**
   - Factor the generation identity, `Completion`/`Stage` transitions, `playing` gate, `claim_eos`, linger-drain, flush/restart, session-failure, stop, and deferred bus-post decision logic out of `rs/moq-gst/src/sink/{session,imp}.rs` into a pure internal state-machine module with zero GLib/Tokio side effects, and have `MoqSink` delegate its lock-protected state transitions to it.
2. **Add bounded two-generation `klaw` verification in `cargo nextest`:**
   - Add `klaw = { workspace = true }` to `[dev-dependencies]` in `rs/moq-gst/Cargo.toml`.
   - Drive the extracted production transitions with `klaw` across bounded two-generation histories racing: all-pads EOS (`maybe_finish_locked`, with zero and non-zero linger), session terminal failure (`fail_session` + `session.failed()` on restart), `enter_playing` / `leave_playing`, linger completion (`drained`), flushing/stream restart (`restart_locked`), duplicate terminal events, deferred unlocked bus posting (`post_current`), and `stop_session`.
   - Model `post_current` (`rs/moq-gst/src/sink/imp.rs:1489-1531`) honestly as two atomic steps because it drops `self.control` before `obj.post_message` / `gst::element_error!`: if a replacement generation or stop arriving between the check and post exposes a real race, fix it inline if small and non-breaking or file a reproducible fix quest.
   - Assert invariants: first terminal outcome per generation sticks (`CompletionState` CAS); no stale linger drain, finalize, or deferred bus post closes or posts for a replacement generation; a still-current clean generation posts EOS at most once, and posts it once playing and drained.
   - Include reachability witnesses (`find`) for both orderings of every race (e.g., `PLAYING` before vs after linger drain, flush/restart before vs after EOS/failure/linger, stop before vs after deferred post) and a negative control with the generation guard dropped that fails the invariant.
3. **Verify:** Run `just rs fast moq-gst` (keeping existing GLib/GStreamer integration tests in `rs/moq-gst/src/sink/imp/test.rs` and `rs/moq-gst/tests/` green) and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - `moq-gst` builds and runs tests against `gstreamer-1.0` development libraries on Linux

## Closes

- [#15196](https://github.com/moq-dev/moq/issues/15196)

## Related

- [Adopt pure-Rattle async drivers in snek ffi and rewrite moq-gst as a direct mir2llvm C-ABI plugin](/quest/parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md) - eventual native Rattle GStreamer plugin rewrite
