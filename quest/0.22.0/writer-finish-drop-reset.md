# [M] Stop Writer::drop from resetting cleanly finished streams on real transports

## Goal

Every `rs/moq-net` control and request stream that calls `Writer::finish()` to cleanly end its send half delivers a QUIC/QMux `FIN` rather than overwriting it with `RESET_STREAM(Cancel)` when the `Writer` drops, and `rs/kixel-net`'s in-memory `SendStream` mirrors real transports (`kuic` and `qmux`) by honoring `reset_at` from a finished-but-unacknowledged state so tests catch any future `finish()`-then-drop regression.

Non-goals:
- Keep `phase = "additive"` (`just api-diff --deny` passes) with no public API or wire changes.
- Preserve `Writer::drop`'s cancel-reset fallback for *unfinished* writers and for polled media group writers (`serve_group.rs`) that intentionally drop/reset unacknowledged bytes while awaiting acknowledgement on staleness or subscriber cancel.

## Plan

### Root cause and call chain

1. `Writer::finish(&mut self)` (`rs/moq-net/src/coding/writer.rs:262-269`) calls `self.stream.as_mut().unwrap().finish()` while leaving `self.stream = Some(stream)`.
2. When that `Writer` is later dropped without calling `Writer::release()` (`rs/moq-net/src/coding/writer.rs:391-393`), `Writer::poll_close()` (`rs/moq-net/src/coding/writer.rs:383-387`), or `Writer::closing()` (`rs/moq-net/src/coding/writer.rs:317-340`), `Writer::drop` (`rs/moq-net/src/coding/writer.rs:689-695`) unconditionally runs `self.reset_stream(StreamError::Cancel.to_code())` -> `stream.reset(Cancel)`.
3. As `Writer::close`'s own doc comment warns (`rs/moq-net/src/coding/writer.rs:297-302`), calling `reset()` after `finish()` discards unacknowledged data and cancels the queued `FIN` on every real transport:
   - `kuic` (`rs/kuic/src/connection/streams/send.rs:138-156`), invoked via `rs/moq-tokio/src/quic/driver/send.rs:399-415` (`web/send.rs:175-182`) and `rs/moq-uring/src/quic/driver/send.rs:316-331` (`web/send.rs:433`), accepts `SendState::DataSent` in `reset()` and overwrites it with `SendState::ResetSent { error_code: Cancel, reliable_size: 0 }`.
   - `qmux` (`rs/qmux/src/session.rs:583-595`) checks only `if self.end == SendEnd::Reset { return; }`, so `reset()` from `SendEnd::Finished` also emits `RESET_STREAM(Cancel)`.
   - Conversely, dropping a finished `SendStream` without calling `reset()` leaves the queued `FIN` retransmitting cleanly.
4. Unit tests missed this because `rs/kixel-net/src/transport/memory.rs:711-740` sets `self.done = true` in `finish()` and early-returns in `reset_at()` when `self.done` is true, turning `reset()` after `finish()` into a silent no-op.

### Verified broken call sites

Every call site below calls `writer.finish()` and then drops `Writer` without releasing or closing it:

- `rs/moq-net/src/lite/subscriber/serve.rs:885-889` (`HeldTrack::drop`): runs `let _ = self.0.writer.finish();` right before Rust drops `self.0` (`Stream` -> `Writer::drop`), so **100% of released `TRACK` streams** on real transports send `RESET_STREAM(Cancel)` instead of `FIN`.
- `rs/moq-net/src/lite/subscriber/serve.rs:378-384` (`TrackServeRun::finish_sub`): when `!finished` (pre-lite-07) or `!version.waits_for_subscriber_fin()`, calls `active.stream.writer.finish()` and returns `false`, immediately dropping `active`.
- `rs/moq-net/src/lite/subscriber/subscribe.rs:1022-1026`: pre-lite-07 idle cancel calls `let _ = active.stream.writer.finish();` then drops `active`.
- `rs/moq-net/src/lite/subscriber/datagrams.rs:324-326` (`DatagramState::Ending`): when `!version.waits_for_subscriber_fin()`, calls `writer.finish()` and returns `Poll::Ready(Ok(()))`, dropping `writer`.
- `rs/moq-net/src/lite/subscriber/announce.rs:285-286`: on clean publisher `FIN`, calls `stream.writer.finish().ok(); return Poll::Ready(Ok(()));`, dropping `stream`.
- `rs/moq-net/src/lite/subscriber/sub_fill.rs:428` + `546-564` (`SubFillState::Send` -> `Active` -> `Done`/`Drain`): calls `stream.writer.finish()` in `Send`, transitions to `Active`, and on `Recv::Ended` transitions to `Done`/`Drain` dropping `stream` without `release()`/`poll_close()`.
- `rs/moq-net/src/lite/subscriber/fills.rs:978-992, 1005, 1091, 1146-1148`: calls `let _ = active.stream.writer.finish(); *finished = true;` at line 1091 (or inherits `finished: true` from `SubscribeOpen` `fin: true` at `subscribe.rs:1458` via `self.one_shot` at line 1005), then later in `Recovery::end` (`fills.rs:978-992`) skips `abort()` when `finished` is `true` (and for `draining: Some(_)` falls into `_ => {}`) and drops `sub` without calling `sub.stream.writer.release()`, so `Writer::drop` resets the stream anyway. Note that `fills.rs:1091` cannot release the writer eagerly because `RecoveryState::Active` stays alive and `fills.rs:1146-1148` can still call `cap()` -> `poll_flush()` -> `poll_buffer` (`writer.rs:162`, which unwraps `self.stream`).
- `rs/moq-net/src/ietf/subscriber/plan.rs:2379-2383` (`Ending::Closed`): calls `stream.writer.finish().ok();` then drops `stream`.
- `rs/moq-net/src/ietf/subscriber/plan.rs:3198` + `3246, 3251, 3260` (`LearnStep::Response` -> `LearnStep::Answered`): calls `let _ = stream.writer.finish();` on `TRACK_STATUS`, then calls `drop(stream)`.
- `rs/moq-net/src/ietf/subscriber/tracks.rs:1045` (`SubscribeTracksState::Draining`): calls `let _ = writer.finish();` and stores `_writer: Some(writer)` while draining `reader`, resetting it on drop if the `FIN` has not been acknowledged.
- `rs/moq-net/src/ietf/subscriber/tracks.rs:1537-1540` (`Watch::poll`): calls `let _ = upstream.stream.writer.finish();` then drops `upstream`.
- `rs/moq-net/src/ietf/subscriber/announce.rs:1023` (`Unsubscribe`): calls `let _ = writer.finish();` and stores `_writer: Some(writer)` while draining `reader`, resetting it on drop.
- `rs/moq-net/src/ietf/session.rs:989, 1035`: calls `writer.finish().ok(); return Poll::Ready(Ok(()));` on close (minor because the session is closing, still worth switching for consistency).

### Trigger scenario

Any client or relay running over `moq-tokio`, `moq-uring`, or `qmux` opens a `moq-lite` track subscription (`TRACK` stream held in `HeldTrack` until the first `SUBSCRIBE` response), or finishes any of the request streams above under non-zero RTT: dropping `Writer` immediately after `finish()` transmits `RESET_STREAM(Cancel)` ahead of or in place of the `FIN`, tearing down the peer's stream with `Cancel` and risking discarding unacknowledged request bytes.

### Fix

1. Add a crate-internal helper on `Writer` (`rs/moq-net/src/coding/writer.rs`), e.g. `pub(crate) fn finish_and_release(&mut self) -> Result<(), Error>` (and/or consuming `pub(crate) fn finish_now(mut self) -> Result<(), Error>`), that calls `self.finish()` and then `self.release()` (`self.take_stream()`) on `Ok(())` so dropping the `Writer` leaves the transport `SendStream`'s queued `FIN` intact rather than sending `RESET_STREAM(Cancel)`. Only use `finish_and_release()` / `finish_now()` where the `Writer` is immediately dropped or never written/flushed again (never on a live state that can still call `poll_flush` -> `poll_buffer`'s `self.stream.as_mut().unwrap()` at `writer.rs:162`). Keep `Writer::finish(&mut self)` for callers that still poll `poll_closed`/`poll_close` or keep `Writer` in an active state.
2. Audit every `writer.finish()` call across `rs/moq-net/src/` and fix each site:
   - Switch immediate-drop / write-complete FIN sites (`HeldTrack::drop`, `TrackServeRun::finish_sub`, `subscribe.rs:1022-1026`, `datagrams.rs:324-326`, `announce.rs:285-286`, `sub_fill.rs:428`, `ietf/subscriber/plan.rs:2379-2383, 3198`, `tracks.rs:1045, 1537-1540`, `ietf/subscriber/announce.rs:1023`, `ietf/session.rs:989, 1035`) to `finish_and_release()` / `finish_now()` (or `poll_close()` where ack-wait is needed), confirming none of them can call `buffer`/`poll_flush` afterwards.
   - For `rs/moq-net/src/lite/subscriber/fills.rs`: keep `active.stream.writer.finish()` at line 1091, guard `cap()` at `fills.rs:1146` with `!*finished` (a finished stream cannot send an update), and release the writer (`sub.stream.writer.release()`) in `Recovery::end` (`fills.rs:978-992`) whenever `finished` is `true` (covering both `draining: None` and `draining: Some(_)`, as well as `one_shot` recoveries whose `finish()` ran at `subscribe.rs:1458`).
   - Verify `TrackServeRun::finish_sub` (`rs/moq-net/src/lite/subscriber/serve.rs:378`) handles the case where `self.fin` already called `finish()` earlier without returning an error that silently drops the writer.
3. Update `rs/kixel-net/src/transport/memory.rs:711-740` so `SendStream` distinguishes `Finished` (unacknowledged while `channel.sent()` is still pending, or under latency) from `Reset`/`Acked`, allowing `reset_at` from `Finished` to overwrite the queued `FIN` with `End::Reset` just like `kuic` (`rs/kuic/src/connection/streams/send.rs:138-156`) and `qmux` (`rs/qmux/src/session.rs:583-595`).

### Verification

- Add a unit test in `rs/kixel-net` verifying `SendStream::finish()` followed by `SendStream::reset()` under latency (before the peer reads `FIN`) delivers a reset rather than `FIN`, matching `kuic`/`qmux`.
- Add regression tests in `rs/moq-net` (including a `HeldTrack` drop test, a `Recovery` pre-lite-07 test where `SUBSCRIBE_DROP` finishes the stream before a late `SUBSCRIBE_START` arrives asserting no panic and clean FIN, and an IETF `TRACK_STATUS` / `Ending::Closed` test over both the updated memory transport and a real `moq-tokio` / `qmux` session) asserting the peer receives a clean `FIN` (not `StreamError::Cancel`).
- Run `just check` and `just test interop --all`.

Public API: none. Wire: none.
