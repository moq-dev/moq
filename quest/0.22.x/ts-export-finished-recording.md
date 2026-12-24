# [M] Pace finished recordings from the start in MPEG-TS export

## Goal

Exporting an already-finished recording with `moq export ts` (both semantic `ts::Export` and `--passthrough` `ts::Release`) writes the entire recording from the start without dropping frames on stalls while keeping 1x output pacing anchored on the first frame, whereas exporting a live broadcast keeps joining at the live edge with live clock acquisition and drift steering.

Boundaries:

- Live TS broadcasts keep existing behavior unchanged: join at the live edge (`at_edge`), skip stalled groups at `delay`, acquire the clock on the freshest frame, steer drift, shed on sink lag, and fail with `Error::EmptyTrack` (`rs/moq-mux/src/error.rs:130`) when a live track's frames all miss the delay (including a live track that starts open and finishes later, as `a_source_that_ends_with_nothing_written_fails` at `rs/moq-mux/src/container/auto/test.rs:155` asserts).
- No public Rust API or wire format changes (`ts::Export` and `ts::Release` detect already-finished recordings automatically; `moq-net`'s existing `Ordered::poll_finished` and `Ordered::poll_largest` suffice).
- `moq export ts --delay 0s` on a finished recording reads from the start and emits immediately in decode order (unpaced because `delay` is zero, merging audio and video by decode time), while on a live broadcast it still joins at the live edge and emits immediately.
- Pure-TS engine refactors remain out of scope (tracked in [kodecs-mpegts](/quest/0.24/kodecs-mpegts.md) and [ts-simplify-export](/quest/0.24/ts-simplify-export.md)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13629](https://github.com/moq-dev/moq/issues/13629)): ✅ keep `ts` paced, starting its clock at the first frame when the track has already finished (rejected: making `ts` unpaced like `mkv` and `flv`, which would drop pacing for live TS players and modulators).

### 1. Replay-mode jitter clock and stall handling (`rs/moq-mux/src/jitter.rs`, `rs/moq-mux/src/container/ts/{export.rs,release.rs}`)

Today `jitter::Buffer::replay()` (`rs/moq-mux/src/jitter.rs:88`, `Engine::replay()` at line 1459) is `#[cfg(test)]` only. It anchors on the first frame (`hold` at line 1755 and `acquired` at line 1767) and disables `late()` re-acquisition (line 1710), while `Engine::full` (lines 2733-2777) already backpressures reads to `delay + lead` ahead of wall time so a long finished recording drains at 1x pace with bounded memory.

Three live-clock behaviors still run when `self.replay == true` and break a finished recording:

- **Disable live drift steering and unmarked-step jumps**:
  - In `Engine::admit` (`rs/moq-mux/src/jitter.rs:1551`), guard `self.steer(...)` with `!self.replay`. A finished recording has no live source clock to track; otherwise archive/cache read bursts or `arrived` clamped to `subscribed` look like infinite positive drift and trip `Error::Drift` after `STEER` (2 s).
  - In `Engine::jumps` (`rs/moq-mux/src/jitter.rs:1642`), guard `unmarked` with `!self.replay` (keeping explicit `restarted` markers active). Otherwise frames read rapidly from cache with a flat `arrived` instant appear to jump forward past `bound` and trigger false re-acquisitions.
- **Shift the replay clock on stalls instead of dropping recording frames**:
  - In `Engine::queue` (`rs/moq-mux/src/jitter.rs:1958-2004`), when `self.replay == true` and `!self.delay.is_zero()`, nothing is live: a relay or object-store fetch stall past `deadline` (`deadline < arrival.arrived` or `deadline < arrival.read`) must NOT return `Push::Late`, drop media, wait for the next sync frame, or fail `Error::Lag`. Instead, shift `clock.anchor` forward by the stall overrun (at least `arrival.arrived.max(arrival.read) - deadline`, and never moving any deadline below `self.horizon`), shift any already-queued frames' deadlines on that generation by the same delta so all tracks stay in lockstep, and queue the frame at its shifted deadline so 1x pacing resumes cleanly with zero lost frames.
  - Guard `ts::Export::shed` (`rs/moq-mux/src/container/ts/export.rs:5296`) with `|| self.jitter.replaying()` and `ts::Release::shed` (`rs/moq-mux/src/container/ts/release.rs:592`) with `|| self.replay` so downstream or fetch stalls never shed recording frames during replay.
- **Decode-order merge at `--delay 0s` in replay mode**:
  - When `self.program.replay && self.program.delay.is_zero()`, hold release in `ts::Export` while any unfinished, non-disabled continuous track has no frame queued in `self.jitter` and is not `ExportSource::caught_up(waiter)` (reusing the helper added in [cli-export-mkv-flv-from-start](/quest/0.22.x/cli-export-mkv-flv-from-start.md), with the `MAX_BYTES` escape hatch), so audio does not race ahead of late-arriving video in arrival order.
- Make `Buffer::replay` / `set_replay` `pub(crate)` so `ts::Export` and `ts::Release` can enable replay mode per program (preserving `ts/export.rs:1099` and `ts/export.rs:1264` send-ahead alignment under `jitter.replaying()`).

### 2. Detect already-finished recordings, read from `Start::Oldest`, and pace SI revisions (`rs/moq-mux/src/container/source.rs`, `consumer.rs`, `ts/export.rs`, `ts/release.rs`)

Today `ts::Export` (`rs/moq-mux/src/container/ts/export.rs:3390-3460`, `5967-6013`) and `ts::Release` (`rs/moq-mux/src/container/ts/release.rs:941-955`) subscribe with `subscribed(delay)` (`max = Some(delay)`), `skipping(s, delay)` (`Order::Descending`, `max_delay = delay`), and `at_edge(s, replay)` (`Join::Live` -> `Start::LATEST`). Even with `with_replay()` (`ts/export.rs:2282`, `ts/release.rs:375`), `Start::Live { max: Some(delay) }` and `Order::Descending` with `max_delay = 1s` still skip everything older than 1 s on a 40 s recording.

For an already-finished recording, track subscriptions must read from `Start::Oldest` with `Delay::default().with_max(None)` and `Order::Ascending` (no `.live()`, no `skipping(delay)`), while `jitter` paces output at `delay` in replay mode:

- **Fast path (catalog already ended before opening tracks)**:
  - In `ts::Export::prepare` (`rs/moq-mux/src/container/ts/export.rs:2761-2785`), drain ready catalog snapshots through `Poll::Ready(None)` (or `Poll::Pending`) before opening tracks (still validating `--track` filters against the first snapshot before applying any newer snapshot). Do the same in `ts::Release::poll_run` (`rs/moq-mux/src/container/ts/release.rs:460-472`).
  - When the catalog track is already ended (`Feed::Ended` in `ts::Export`, `self.catalog.is_none()` in `ts::Release`), mark the program as replaying immediately and subscribe tracks directly with `Delay::default().with_max(None)` (`Start::Oldest`, `Order::Ascending`) and `jitter` in replay mode with zero extra round-trips.
- **Media-track / relayed path (already-finished tracks when catalog has not yet returned `None`)**:
  - Expose an internal already-finished probe on `Consumer` (`rs/moq-mux/src/container/consumer.rs`) and `ExportSource` (`rs/moq-mux/src/container/source.rs`) built on `moq_net::track::Ordered::poll_finished` (`rs/moq-net/src/model/track/ordered.rs:620`) and `poll_largest` (`rs/moq-net/src/model/track/ordered.rs:626`), distinguishing three states before any frame is released:
    1. *Unknown*: waiting for the track's initial subscription answer (remote `TRACK_INFO` / `SUBSCRIBE_START`).
    2. *Already finished*: `poll_finished` resolved to `Poll::Ready(Ok(_))` at open (in-process/cached) or alongside the initial answer before the track ever parked live with `poll_finished` pending.
    3. *Confirmed live*: the track settled live (open with `poll_finished` still `Poll::Pending`, e.g. `poll_largest` yielded `Some(_)` followed by `Pending`, or an empty open track parked waiting for live media as in `a_source_that_ends_with_nothing_written_fails`). Once confirmed live, a later finish never flips the program to replay.
  - Before any output has been emitted on a program (and at most once per program so it can never loop), if every subscribed continuous track reports *already finished* (or the catalog ends while no continuous track is *confirmed live*, covering `moq-lite-06` and `moq-transport` relays where `catalog.json` finishes immediately), switch that program into replay mode: drop the live-edge track handles, reopen tracks (and SI tracks in `ts::Export`) from `Start::Oldest` with `Delay::default().with_max(None)` and `Order::Ascending`, reset `psi` / `video_start` / pending buffers, and put that program's jitter engine into replay mode.
  - Keep a live broadcast where one track ended early while another is still live in live mode (the live track is *confirmed live*).
  - Scope auto-detected replay per `Program` (and per `Pending` replacement in `ts::Export` and `ts::Release`), rather than inheriting an auto-detected `replay` flag across `--stitch` onto a live replacement (`ts/export.rs:4043`; keep test-only `with_replay` override behavior intact if tests still rely on it).
- **Stage all SI revisions by media timestamp during replay (`rs/moq-mux/src/container/ts/export.rs:1815-1955`)**:
  - In `SiTrack::poll` (`ts/export.rs:1815-1823`, `1863-1928`), live SI tracks subscribe with `Start::Live { min: Some(max_age), max: Some(max_age) }` and non-clock tables (`!self.clock`, such as EIT/SDT/NIT) drain all queued groups immediately to the newest revision. If replay simply switches SI subscriptions to `Range::ALL`, an EIT now/next update at 30 minutes would be drained at second 0 and emitted for the entire first half hour.
  - In replay mode, subscribe SI tracks with `Range::ALL` (`Start::Oldest`, `Order::Ascending`) AND stage **every** SI track's revisions one group at a time behind `self.future` until `advance(timestamp)` reaches `revision.timestamp` (reusing the exact single-lookahead `self.pending` -> `self.future` / `advance` path that `self.clock` TDT/TOT tables already use at lines 1864-1955, promoting any initial revision at or before the first media timestamp immediately so time 0 carries the initial SI and mid-recording EIT/SDT/NIT changes take effect at their media timestamps).

### 3. Docs and CLI help (`rs/moq-cli/src/args.rs`, `doc/bin/cli.md`, `doc/bin/ts.md`)

- Update `Transport::delay` help text (`rs/moq-cli/src/args.rs:1523`), `doc/bin/cli.md` (`Retention and latency`, lines 242-243), and `doc/bin/ts.md` (`Export`, lines 45-47) to note that finished recordings export from the start at real-time pace anchored on the first frame (and `--delay 0s` exports a finished recording unpaced from the start), while live exports join at the live edge and stay paced.
- Check whether `rs/moq-cli/MIGRATE.md` needs a brief note (additive fix for finished recordings; live `export ts` behavior is unchanged, so no migration action is required).

### 4. Verification

- **CLI archive replay tests (`rs/moq-cli/src/subscribe/test.rs`)**:
  - Extend `an_export_reads_a_recording_from_the_start` (line 320) to cover `ts` (default `--delay` unset and explicit `--delay 1s`, plus `--delay 0s`) across `import archive` uptimes `0, 1, 35, 3600` seconds on a 40 s recording (longer than both `--delay` and default 30 s `max_age`), asserting all `0..FRAMES` are written, PCR timing stays within 10 ms of 1x pace when paced (mirroring `ts_reaches_stdout_as_it_is_released` at line 141), and `--delay 0s` writes all frames immediately without waiting 40 s.
  - Add a matching test for `export ts --passthrough` over a finished archived passthrough recording (`ts::Release`), verifying all packets are written from the start at 1x PCR pace.
- **Relay, stall, interleaving, and SI tests (`rs/moq-mux` / `rs/moq-net-tests`)**:
  - Export a finished 40 s recording through a relay over `moq-lite-07`, `moq-lite-06`, and `moq-transport` with `ts::Export` (default auto delay and explicit `--delay 1s`) and `ts::Release`, verifying complete delivery from frame 0 with zero `Error::Drift` and zero `Error::EmptyTrack`.
  - **Fetch stall and slow-link tests**: pause upstream group delivery for 3 s mid-recording during paced `ts::Export` and `ts::Release` replay at `--delay 1s` (and test a link delivering slower than 1x), verifying zero dropped frames, zero `Error::Lag`, and resumed 1x pacing across all tracks after the stall.
  - **Delayed-video `--delay 0s` replay test**: audio arrives immediately while video arrives late during a finished-recording `ts::Export` at `Duration::ZERO`, verifying audio and video interleave in decode order rather than arrival order.
  - **SI revision timing test**: finished recording with a non-clock SI table (EIT now/next) changing partway through, verifying the initial EIT is emitted before the change timestamp and the updated EIT takes effect only once media reaches its timestamp.
  - Test a finished media track whose catalog stays open (detects already-finished track and replays from start).
  - Test a live broadcast where audio ended early while video stays live (stays in live mode, does not restart from group 0).
  - Test `--stitch` from a finished broadcast onto a live replacement (replacement runs in live mode, not replay).
  - Confirm existing `rs/moq-mux/src/container/auto/test.rs` (especially `a_source_that_ends_with_nothing_written_fails` at line 155) and `ts_reaches_stdout_as_it_is_released` continue passing unchanged.
- Run `just ci`, `just api-diff --deny --changed=origin/main`, and `just test interop` (no wire or public API changes).

Public API: none. Wire: none.

## Required

- [Read MKV and FLV exports from the start unless --delay is set](/quest/0.22.x/cli-export-mkv-flv-from-start.md) - ships the MKV and FLV half first, adds `ExportSource::caught_up`, and extends the shared CLI recording test harness

## Closes

- [#13629](https://github.com/moq-dev/moq/issues/13629)

## Related

- [Replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports](/quest/0.22.x/mux-export-catalog-history.md) - catalog history replay for unbounded container exports
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - future pure-TS engine extraction (leaves MoQ `Export`/`Release` adapters in `moq-mux`)
- [Simplify TS export Program handoff and CLI runner](/quest/0.24/ts-simplify-export.md) - future `Program` handoff and CLI `Follower` cleanup
- [moq-dev/moq#13631](https://github.com/moq-dev/moq/pull/13631) - precedent making `fmp4`, `mp4`, `h264`, and `h265` read from the start unless `--max-delay` is set
