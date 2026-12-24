# [M] Treat kuic set_window(0) as pause and drain paced streams in moq-net

## Goal

Stop `kuic` from evicting an active receive stream that has unread data between `poll_lease` calls (fixing [moq-dev/moq#13449](https://github.com/moq-dev/moq/issues/13449) and the single-stream eviction bug under `moq-tokio`'s default 4 MiB / 4 MiB windows) by treating `set_window(0)` as the sole pause signal for unread-data eviction, and update `moq-net` so paced streams use `set_window(0)` while continuing to drain already-granted bytes and parked streams set `set_window(0)` until unparked.

Non-goals: adding a new pause/resume API to `kuic` or `poll::RecvStream`; changing public API signatures or wire formats; shrinking `moq-tokio`'s `DEFAULT_STREAM_RECEIVE_WINDOW`.

## Plan

Imported 2026-12-23 from [#13449](https://github.com/moq-dev/moq/issues/13449).

Decided 2026-12-23 (maintainer, `/quest-import` of [#13449](https://github.com/moq-dev/moq/issues/13449)):
- **No new `kuic` pause/resume API**: `set_window(0)` IS pause (rejected: adding explicit `pause`/`resume` methods; keeping `filled`/`want` heuristics in `unlooked`).
- **In `kuic`**: delete the `filled`/`want` guessing from `unlooked`. Any stream with `window > 0` (the default) and unread data is never evicted between `poll_lease` calls. Only a stream with `set_window(0)` is eligible for unread-data eviction if `MAX_DATA` runs out (in addition to stopping `MAX_STREAM_DATA`); restoring `set_window(window > 0)` makes it active and un-evictable again.
- **In `moq-net`**: always try to drain buffered bytes from receive streams so paused streams never hold `MAX_DATA` credit indefinitely:
  - In `poll_pace`, call `set_window(0)` to stop granting new `MAX_STREAM_DATA` while continuing to drain already-buffered/already-granted bytes (returning `MAX_DATA` immediately), restoring the window via `set_window` once pacing reopens; keep `window >= 1` while `shaper` is actively reading.
  - At the parked sites in `lite/subscriber.rs` (`Accept`, duplicate `Hold`, `Setup`), call `set_window(0)` while parked and restore the window on unpark so peers cannot send more bytes and `kuic` can still evict them if `MAX_DATA` fills up before they can drain.

### Verified code paths on `origin/main`

- `rs/kuic/src/connection/streams/lease.rs`:
  - `unlooked` (line 63): `(unread > 0 && (!lease.filled || lease.want.is_some())) || lease.ready || lease.out`. A reader that leased once (`filled == true`), released, and has not polled again (`want == None`, `out == false`) has `unlooked == false` even when `unread > 0`, so `evict_after_arrival` evicts it as soon as `data_recvd == window_max_data`.
  - `Leased::arrived` (line 230) and `Leased::rank_once` (line 241) gate ranking on `self.filled`.
  - `Stream::set_window` (line 637) and `Stream::put_back` (line 621) update `recv.window` and queue `MAX_STREAM_DATA` without updating `unlooked`, `ranks`, or running `unstick()`.
  - `StreamsState::evict_if_stuck` (line 783), `trim_unlooked` (line 840), and `check_leases` (line 914).
- `rs/kuic/src/connection/streams/recv.rs`:
  - `Recv::window` (`Option<u64>`, line 143, `None` by default so effective window is `stream_receive_window > 0`).
  - `Recv::max_stream_data` (line 284): `let window = stream_receive_window.max(self.lease.wanted())` currently widens a `0` window to `lease.wanted()` if `poll_lease` parks while `window == Some(0)`.
  - `Recv::credit` (line 323) reports bytes already buffered/held plus remaining granted `MAX_STREAM_DATA` up to `final_offset`.
- `rs/kuic/src/connection/streams/state.rs`:
  - `received` (line 443) and `received_reset` (line 544) call `rs.lease.arrived(id)` and insert `id` into `self.unlooked`.
  - Three existing tests evict a stream that holds unread bytes in `assembler` without calling `set_window(0)`: `evicted_stop_issues_stream_credit` (line 6167), `reset_stream_ranks_by_held_credit` (line 6253), and `evicted_stop_with_reordered_fin_gap_still_sends_stop_sending` (line 6611, which leaves 100 unread bytes past a reordered FIN gap on `low`). Three other tests leave untaken bytes in `lease.len` with `want == None` without pausing (`stuck_window_evicts_past_shrink_debt` at line 5393, `stuck_window_evicts_the_newest_tie` at line 5971, and `lease_out_holds_eviction_off` at line 6047).
- `rs/kuic/src/config/transport/mod.rs` (`RECEIVE_WINDOW = 4 << 20`, `STREAM_RWND = 1.25 MB`) vs. `rs/moq-tokio/src/quic.rs` (`DEFAULT_RECEIVE_WINDOW = 4 << 20`, `DEFAULT_STREAM_RECEIVE_WINDOW = 4 << 20`, lines 302 and 312): with equal 4 MiB defaults, a single active stream can fill the connection window between `poll_lease` calls and get evicted.
- `rs/kuic/src/connection/streams/lease/model.rs` and `budget.rs` (`klaw` receive-credit model), plus `rs/kuic/README.md` (lines 139-140, 197) and `rs/kuic/AGENTS.md` (per-packet instruction count requirement via `just bench-kuic count`).
- `rs/moq-net/src/coding/reader.rs` (`Pause` at line 170, `poll_read_frame` at line 569, `poll_admit` at line 696, `poll_pace` at line 724) and `rs/moq-net/src/transport/boxed.rs` (`Pacing` / `Shaper::window` at lines 319-375, `Budgeted` at lines 730-820 and 1182-1275):
  - `Shaper::window` (line 367) can return `0` while actively reading when `room == Some(0)`, `unsealed == 0`, and `allowance == 0` (high slot index or zero-allowance test mocks).
  - `Budgeted::pause` (line 1236) currently calls `set_window(allowance)` and parks on `poll_reset`, holding unread/already-granted bytes in `kuic` instead of calling `set_window(0)` and draining them.
- `rs/moq-net/src/lite/subscriber.rs` parked sites: `Accept` (lines 1903-1922), duplicate `Hold` (lines 1945-1960), and `Setup` (lines 2008-2018). Also `rs/moq-net/src/ietf/subscriber.rs` (`Resolve` at lines 6514-6529) sets `RECV_PARKED` and parks on `poll_reset`.
- `rs/qmux/src/session.rs` (lines 835, 935), `rs/moq-uring/src/quic/driver/recv.rs` (lines 191, 333), `rs/moq-uring/src/quic/web/recv.rs` (lines 75, 222, 242), `rs/moq-uring/src/transport/local.rs` (line 215), and `rs/moq-tokio/src/quic/{driver,web}/recv.rs` already forward `set_window(window)` directly to `kuic` with no non-zero clamping.

### Steps

1. **Update `kuic` eviction and `set_window(0)` semantics (`rs/kuic/src/connection/streams/`)**:
   - Add `Recv::is_paused(&self) -> bool { self.window == Some(0) }` in `recv.rs`.
   - In `recv.rs` (`Recv::max_stream_data`), do not widen `window` via `lease.wanted()` or set `short` when `self.window == Some(0)`, so draining a paused stream with `poll_lease` never grants new `MAX_STREAM_DATA` past already-granted credit.
   - In `lease.rs`, remove `Leased::filled` and replace `unlooked` so any active stream (`!recv.is_paused()`, i.e. `window > 0` or default `None`) with unread data holds eviction off, whether those unread bytes still sit in the assembler (`unread > 0`) or were moved into `lease.len` on an earlier partial read (`lease.len > 0 && lease.want.is_none()`): `(!paused && (unread > 0 || (lease.len > 0 && lease.want.is_none()))) || (unread > 0 && lease.want.is_some()) || lease.ready || lease.out`. Keeping `lease.want.is_none()` on the `lease.len > 0` branch ensures a reader actively waiting in `poll_lease` for more than it holds (`want.is_some()` with `unread == 0`) remains evictable so a window full of partial messages never deadlocks; keeping `(unread > 0 && lease.want.is_some())` preserves gap protection when a paused reader drains behind a gap. Clear stale `want`/`ready` when `Stream::set_window(0)` pauses an unpolled stream.
   - Update `Stream::set_window` and `Stream::put_back` (and `Stream::restore`) so:
     - Setting `window == 0` removes `id` from `unlooked` when `!unlooked(recv)`, ranks `id` in `ranks` whenever `recv.reader == Reader::Reading && recv.unread_credit() + recv.lease.held > 0` (even if never leased before), and runs `self.unstick()` (before computing the returned `credit` in `Stream::set_window`, and on `restore` when `lease.window == Some(0)`).
     - Restoring `window > 0` re-inserts `id` into `unlooked` when `recv.reader == Reader::Reading && unlooked(recv)`.
   - Update `StreamsState::received` and `received_reset` (`state.rs`) to rank on arrival when `rs.is_paused()` (active streams rank on `fill()` or on `set_window(0)`), and insert into `self.unlooked` when `unlooked(rs)` holds.
   - Update `StreamsState::check_leases` (`lease.rs`) to assert that every `Reading` stream with `(is_paused() || lease.held > 0)` and `unread_credit() + lease.held > 0` is ranked, and every `Reading` stream with `unlooked(recv)` is in `self.unlooked`.
   - Update existing `state.rs` tests that model a parked stream holding unread/untaken bytes (`evicted_stop_issues_stream_credit`, `reset_stream_ranks_by_held_credit`, `evicted_stop_with_reordered_fin_gap_still_sends_stop_sending`, and any test leaving untaken bytes in `lease.len` without `want`, such as `stuck_window_evicts_past_shrink_debt`, `stuck_window_evicts_the_newest_tie`, and `lease_out_holds_eviction_off`) to either call `set_window(0)` (when testing a parked stream) or register a `want` via `poll_lease` (when testing a waiting reader).
   - Update doc comments on `poll_lease`, `evict_if_stuck`, `set_window`, and `rs/kuic/README.md` (lines 139-140 and 197).

2. **Update `moq-net` active floor, paced draining, and parked streams**:
   - **Active shaper floor (`>= 1`)**: clamp active targets in `Shaper::window` (`rs/moq-net/src/transport/boxed.rs`) and `budget::window` (`rs/kuic/src/connection/streams/lease/budget.rs`) to `.max(1)` when `stream > 0` so active shaping never accidentally pauses a stream with `set_window(0)`.
   - **Paced draining (`coding/reader.rs` + `transport/boxed.rs`)**:
     - When `paced` is `Poll::Pending` on a transport supporting `set_window`, call `set_window(0)` to stop granting new `MAX_STREAM_DATA` and check the remaining granted/buffered credit returned by `set_window(0)`.
     - Inside an already-admitted frame (`poll_read_frame`): while already-granted/buffered credit remains (`credit > 0`), keep `window == 0` (preventing `Shaper` from raising it while paused) and continue draining into the frame so `lease.release()` returns `MAX_DATA` immediately; once drained (`credit == 0`), park on `poll_reset(waiter)` with zero `MAX_DATA` held.
     - At `poll_admit` (before a frame is created): because admitting trims the 32 MiB live tail to fit the declared frame size (`coding/reader.rs:693`), do not admit a frame whose declared size would shed frames the fastest reader still wants. Only admit and drain when the declared size fits the tail without shedding; otherwise call `set_window(0)` and park on `poll_reset(waiter)` so the peer gets no new `MAX_STREAM_DATA` and `kuic` can evict the stream if `MAX_DATA` runs out.
     - Guard `poll_read_frame` (`coding/reader.rs:584`) against stalling when paused mid-segment (`self.unreleased > 0` and `window == 0`): still poll `frame.poll_ready(waiter, window)` while paused so reopening the pace gate calls `resume()` and restores `window >= 1` via `set_window`.
     - Verify how `pace.rs` comments/logic, `lease_model_pace`, `lease_model_budget`, and `boxed/test.rs` interact with draining already-granted bytes (credit granted before shrinking to `0` stays bounded by `Shaper`/`allowance`, draining frees `MAX_DATA` instead of holding it in `kuic`, and unshaped transports where `set_window` returns `None` keep the existing half-window `Shared::paused` cap).
   - **Parked sites**: expose a `set_window` / park-unpark helper on `coding::Reader` and `transport::boxed::RecvStream` (keeping `Budgeted`'s `Shaping` state in sync on restore), and call `set_window(0)` while parked and restore on unpark at all 3 parked sites in `rs/moq-net/src/lite/subscriber.rs` (`Accept`, duplicate `Hold`, `Setup`) and at `Resolve` in `rs/moq-net/src/ietf/subscriber.rs` (lines 6514-6529).

3. **Update `kuic`'s `klaw` receive-credit model (`rs/kuic/src/connection/streams/lease/model.rs`)**:
   - Align `model.rs` (and `budget.rs`) with `set_window(0)` pause, draining already-granted bytes, active `window >= 1`, and removed `Leased::filled`, keeping all small and ignored release-mode `klaw` graphs passing (`just rs quic-sim`).

4. **Verify transport forwarding and trait docs (`qmux`, `moq-uring`, `moq-tokio`, `kixel-net`)**:
   - Confirm `set_window(0)` and restoring `set_window(window > 0)` forward cleanly through `rs/qmux/src/session.rs`, `rs/moq-uring`, and `rs/moq-tokio`, and that `poll_reset` wakes on `Error::Evicted` when a `set_window(0)` stream is evicted.
   - Update the `poll::RecvStream` and `poll::RecvStream::set_window` doc comments in `rs/kixel-net/src/transport.rs` (lines 1131 and 1189) to document that `set_window(0)` marks a stream paused/evictable while any nonzero window holds eviction off for unread/untaken bytes between polls.

### Verification

- `rs/kuic/src/connection/mux/tests.rs`:
  - Add `a_reader_between_polls_keeps_its_stream` from [#13449](https://github.com/moq-dev/moq/issues/13449) (verify it fails before the fix and passes after).
  - Add a default-limits single-stream test (4 MiB connection window / 4 MiB stream receive window, matching `moq-tokio`/`moq-uring`) verifying a single active stream between polls is never evicted.
- `rs/kuic/src/connection/streams/state.rs` and `rs/kuic/src/tests/mod.rs`:
  - Active between-polls protection when untaken bytes remain in `lease.len` after a partial read/release (e.g. leasing a burst, taking part, releasing, and having another stream spend the rest of the connection window and call `poll_lease` before the first stream polls again).
  - Paused (`set_window(0)`) eviction tests: paused stream holding unread bytes (leased earlier or never leased) is evicted when `MAX_DATA` runs out; calling `set_window(0)` on an unread stream while `MAX_DATA` is already full triggers eviction immediately; restoring `set_window(window > 0)` makes it active/un-evictable again; `poll_lease` while `window == 0` grants no new `MAX_STREAM_DATA`.
- `rs/moq-net` and `rs/moq-tokio`:
  - Paced-stream draining tests (verifying `set_window(0)` stops new `MAX_STREAM_DATA`, already-granted bytes drain and return `MAX_DATA`, active `Shaper` stays `>= 1`, reopening restores `window >= 1` including mid-segment, and `lease_model_pace` / `lease_model_budget` stay in sync).
  - Parked-stream `set_window(0)` tests covering `Accept`, duplicate `Hold`, and `Setup` in `lite/subscriber.rs` (plus `Resolve` in `ietf/subscriber.rs`) and `rs/moq-tokio/tests/integration/receive_credit.rs` (including `groups_waiting_for_track_info_give_way_first`).
- Formal & perf checks:
  - `just rs quic-sim` (runs all `klaw` `lease/model.rs` release graphs with debug assertions and overflow checks).
  - `nix develop --command just bench-kuic count` (per `rs/kuic/AGENTS.md`, report the full instruction-count table in PR `## Validation`).
  - `just ci` on the final head.

### Rollout & coordination notes

- **Merge overlap**: open PR [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303) edits `rs/kuic/src/connection/streams/lease.rs`, `recv.rs`, `state.rs`, and `rs/kuic/README.md`; coordinate or expect minor conflict resolution depending on landing order.
- **`release` backport candidate**: `kuic` is published on `release` and this fix makes no public API or wire change; once it lands on `main`, consider opening a `0.22.0` port quest to backport it onto `release`.

Public API: none. Wire: none.

## Closes

- [#13449](https://github.com/moq-dev/moq/issues/13449)

## Related

- [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303) - open PR also editing `rs/kuic/src/connection/streams/{lease,recv,state}.rs` and `rs/kuic/README.md`
