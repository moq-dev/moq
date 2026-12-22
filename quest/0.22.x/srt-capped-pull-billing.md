# [M] Bill only sent media on capped SRT pulls

## Goal

A capped `moq-srt` pull's traffic stats count only media actually handed to the SRT sender, for both remuxed (`ts::Export`) and passthrough (`ts::Release`) exports. Skipped groups and unsent packets are not billed as delivered.

Non-goals: changing `moq_srt::Export::wire` (which already counts socket bytes), changing the bitrate cap or group-skip policy introduced in [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132), or changing billing for other gateways.

## Plan

Decided 2026-12-22 (AFK, `/quest-import` of [moq-dev/moq#13135](https://github.com/moq-dev/moq/issues/13135)):
- ✅ Add an additive `moq-mux` API so a caller can take completed `moq_net::stats::Bill` charges out of `ts::Export` and `ts::Release` (and through `ts::Follower`) instead of having them billed inside the muxer, and have `moq-srt` deliver them only when the corresponding packets are handed to the SRT sender (rejected: a pre-mux admission hook on `moq-mux` exporters, which has to decide up to a second ahead of the wire to account for already-scheduled media and reverses [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132)'s design keeping pacing and group skips in `moq-srt` on muxed packets).

### Current behavior on `main`

- `ts::Export::poll_output` (`rs/moq-mux/src/container/ts/export.rs:2419-2424`) bills each completed unit via `bill.deliver(bytes)` as its last packet leaves `Spread`, before the caller decides whether to send or skip the run.
- `ts::Release` (`rs/moq-mux/src/container/ts/release.rs:170-175`) bills each passthrough object in `Drop for Going` via `self.bill.deliver(self.spread.sent() as u64)` as soon as its runs finish leaving `Release` or `Release` drops.
- `moq_net::stats::Bill::deliver` (`rs/moq-net/src/stats.rs:3274-3280`) records both `meter.frames(1)` and `meter.bytes(bytes)` per call.
- WHEP already bills only frames it sends (`only_sent_frames_are_billed` in `rs/moq-webrtc/src/rate/egress/test.rs:97`).
- `moq_srt::Export::rate` does not exist on `main` yet; it is introduced in draft PR [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132).

### Design

1. **Additive `moq-mux` API (default behavior unchanged)**:
   - Keep `ts::Export` and `ts::Release` billing internally by default so existing callers (`moq-cli`, `moq-transcode`, benchmarks, and tests) need no changes.
   - Do not add TS-specific charges to `moq_mux::container::Frame` (`rs/moq-mux/src/container/mod.rs:120-122`): even though `Frame` is `#[non_exhaustive]`, it is shared across all container formats and billing metadata does not belong on it.
   - Add an opt-in mode (for example a builder setter on `ts::Export` and `ts::Release`) that defers internal `Bill::deliver` calls and exposes completed charges to the caller alongside or immediately after each returned run, plus forwarding access through `ts::Follower` (`rs/moq-mux/src/container/ts/follower.rs:266`), which `moq-srt`'s `ts::Subscriber` (`rs/moq-srt/src/ts.rs:304-307`) wraps.
2. **Per-PID packet-positioned charges for `ts::Export`**:
   - A single output run can mix packets from multiple PIDs, and [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132) skips groups per PID. Returning charges only at run granularity cannot tell whether a given PID's packets in that run were sent or skipped.
   - Carry the unit's PID (`unit.pid` is already available where `charges` are recorded at `rs/moq-mux/src/container/ts/schedule.rs:1980` and `rs/moq-mux/src/container/ts/schedule.rs:2492`) and its packet offset within the returned run (mapped through `Slot::layout` at `rs/moq-mux/src/container/ts/schedule.rs:936-944` and `Spread::sent()`).
   - A partly sent unit (for example when a pull tears down mid-unit or drops packets before the unit's last packet) must neither bill twice nor bill the whole unit as delivered.
3. **Deferred billing for `ts::Release` (passthrough)**:
   - When external billing is enabled on `ts::Release`, suppress `Going::drop` (`rs/moq-mux/src/container/ts/release.rs:170-175`) from billing bytes that `moq-srt` has not sent, so a skipped passthrough run is not billed and a sent one is never double-billed.
   - Because `ts::Release` spreads one passthrough MoQ object across multiple 7-packet runs (`RUN = 7 * 188`, `rs/moq-mux/src/container/ts/release.rs:21`) and `Bill::deliver` increments `frames(1)` on every call, hand out the object's `Bill` and byte accounting so `moq-srt` delivers once per completed (or torn-down partial) object for the bytes actually handed to the SRT sender, rather than counting every 7-packet run as a frame.
   - Keep seam marker packets (`Going::markers`, `rs/moq-mux/src/container/ts/release.rs:162-163`) unbilled.
4. **`moq-srt` egress integration**:
   - In `moq-srt`'s capped pull send path (`rs/moq-srt/src/ts.rs` and `rs/moq-srt/src/server.rs`, updated by [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132)), enable deferred billing on `ts::Export` and `ts::Release` when rate-capping is active (or uniformly on the SRT egress path).
   - Match each charge to the packets that survive group skipping and are actually handed to the SRT sender, delivering the charge on send and dropping charges for skipped packets.
   - Ensure teardown mid-unit or mid-passthrough-object flushes only what was already handed to the SRT sender and drops buffered unsent charges.
5. **Tests**:
   - Capped pull (remuxed): viewer traffic stats equal the media bytes actually handed to the SRT sender, excluding skipped groups, mirroring `only_sent_frames_are_billed` (`rs/moq-webrtc/src/rate/egress/test.rs:97`).
   - Capped pull (passthrough): viewer traffic stats equal the passthrough bytes actually handed to the SRT sender, excluding dropped packets/groups, with frame counts matching delivered objects.
   - Uncapped pull: traffic stats match existing behavior for both remuxed and passthrough exports, and default `ts::Export`/`ts::Release` callers without deferred billing continue billing internally.
   - Teardown mid-unit: dropping or closing a pull mid-unit or mid-passthrough-object never bills twice and never bills an unsent whole unit.

Public API: additive opt-in deferred billing API on `moq_mux::container::ts::{Export, Release, Follower}` (default behavior unchanged); no `container::Frame` changes and no `moq-srt` public API changes. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132) merges to `main` (introduces `moq_srt::Export::rate` and the capped pull skip path this quest fixes billing for; check with `gh pr view 13132 -R moq-dev/moq --json state`)
- moq-dev/moq: [moq-dev/moq#13093](https://github.com/moq-dev/moq/pull/13093) merges to `main` (edits `rs/moq-mux/src/container/ts/export.rs`; check with `gh pr view 13093 -R moq-dev/moq --json state`)

## Closes

- [#13135](https://github.com/moq-dev/moq/issues/13135)

## Related

- [moq-dev/moq#13059](https://github.com/moq-dev/moq/pull/13059) - plans `srt-playback-pacing-and-gso.md`, which touches the same SRT send path and `ts::Export`/`ts::Release`
