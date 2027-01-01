# [L] Chain browser video renditions for ABR step-down and recovery

## Goal

A congested browser publisher using `@moq/publish` (including `@moq/room`'s camera and screen simulcast pairs) automatically disables higher video renditions its bandwidth grant cannot fund (advertising `enabled: false` in the catalog at `js/hang/src/catalog/video.ts:236`, stopping encode, and protecting lower renditions' share so viewers step down cleanly) and safely probes and re-enables disabled renditions with hysteresis once uplink capacity recovers, mirroring Rust's `Policy::lower` / `Options::lower` / `Producer::rung` design.

Boundaries and non-goals: probing for a disabled rendition is wire-level on `moq-lite-08-wip`, never a trial that flips its catalog entry to `enabled: true`. Sessions without a probe sender (`moq-lite-07`, moq-transport, the WebSocket fallback, or no send estimate) never disable a rendition and only lower its bitrate, as today. Probing on a peer's behalf is out of scope (`js/net` keeps advertising PROBE `Report`), and so is [single-viewer feedback bitrate adaptation](/quest/0.23.x/feedback-bitrate-adaptation.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` on [#13804](https://github.com/moq-dev/moq/issues/13804)): ✅ plan a separate `[L]` quest for JS ABR rendition chaining mirroring Rust's `lower` API alongside `[S]` even video dimensions (rejected: planning even dimensions only and leaving apps to toggle `enabled` manually).

Decided 2026-12-25 (maintainer, `/quest-back`), moving this quest from `0.22.x` to `0.23`:

- ✅ Probe the uplink at the wire level, with a stream or datagram on `moq-lite-08-wip`, without flipping catalog `enabled: true` (rejected: periodic trial re-enable, which would pull viewers onto a rendition a congested link can't carry). This reverses the 2026-12-07 rejection of padding probes for `moq-lite-08-wip` only.
- ✅ `@moq/publish` API: `encoder.rung(): Video.Rung`, `EncoderProps.lower?: Video.Rung`, and `Broadcast.video(name, { priority })`, mirroring Rust (rejected: passing the lower `Video.Encoder` itself).

Decided 2026-11-07 (maintainer): mirror `moq_mux::rate::Policy`'s constants (`(max + 2 * lower) / 3`, 5% hysteresis, 4 s ramp), with no extra knob.

What exists: `js/publish` already advertises `enabled: false` in the catalog (`js/publish/src/video/encoder.ts:806-813`), and `js/net`'s `Allocator` computes an unwatched reservation's rejoin slice through `plan.rejoin(entry)` (`js/net/src/bandwidth.ts:201-208`).

### 1. Shared rate-control state machine (`js/publish/src/rate.ts`)

Mirror `rs/moq-mux/src/rate.rs` using `@moq/clock` (`Instant`, `Duration`) so all transitions are deterministic under `Manual` clock:

- Constants: `HYSTERESIS = 20` (5% deadband), `RAMP = Duration.secs(4)` (25%/s recovery ramp), `RETRY = Duration.millis(200)`.
- `Policy`: `{ max: number; min?: number; lower?: number }` (`min` defaults to `Math.min(Math.floor(max / 20), 64_000)`).
- Band boundary: when `lower !== undefined && lower < max`, `boundary = Math.floor((max + 2 * lower) / 3)` (exact parity with `rs/moq-mux/src/rate.rs:94-99`); `lower >= max` leaves no band and never disables.
- `Target`: `{ kind: "enabled"; bitrate: number } | { kind: "disabled" }`.
- `Control`:
  - Drops apply immediately; raises ramp at 25%/s subject to the 5% deadband (exempt when settling directly onto `max`).
  - Disables below `boundary` only while a session probes for the reservation (`probed === true`), resuming at `boundary` once the grant clears `Math.min(max, boundary + Math.floor(boundary / HYSTERESIS))` and ramping from `boundary` via `deadline()` timers.
  - Missing estimate (`undefined`, e.g. WebSocket fallback, Safari stub, `Allocator.unlimited()`) holds the current target and never disables.

### 2. Descending track priority and chaining API (`js/publish/src/broadcast.ts`, `js/publish/src/video/encoder.ts`, `js/publish/src/video/index.ts`)

- **Track priority in `Broadcast` (`js/publish/src/broadcast.ts`):**
  - Add an optional `options?: { priority?: number }` parameter to `Broadcast.video(name, options?)`, defaulting to `Catalog.PRIORITY.video` (`60`) and validating signed `i8` bounds (`-128..127`). Pass that priority to `Container.trackInfo({ maxAge, priority })` (`js/publish/src/broadcast.ts:619`).
  - A higher `Video.Encoder` chained above `lower` registers at `Math.max(-128, lower.priority - 1)` (mirroring `rs/moq-video/src/encode/producer.rs:235-238`), so `Moq.Bandwidth.Allocator` fills lower renditions before higher ones see any budget and QUIC stream priority protects lower rungs and audio during congestion and probes.
- **`Video.Rung` handle and `EncoderProps.lower` (`js/publish/src/video/encoder.ts`):**
  - Mirror Rust's `Producer::rung()` and `Options::lower` (`rs/moq-video/src/encode/producer.rs:40-49, 77-99, 344-349`, `rs/moq-cli/src/publish/file.rs:212`):
    - Export `Video.Rung`: a lightweight read-only handle returned by `encoder.rung()` carrying `readonly priority: number`, reactive `ceiling: Getter<number | undefined>`, and reactive `enabled: Getter<boolean>` (true only while the lower rung is open, healthy, and neither user-disabled nor ABR-disabled).
    - Add optional `lower?: Video.Rung` to `EncoderProps` (fixed at construction like `name`, because track `Info.priority` is immutable on a created track).
    - Once the lower encoder closes, enters a fatal error, or is manually disabled (`in.enabled === false`), its `Rung.ceiling` becomes `undefined`, so the rung above treats itself as the lowest live rung and never disables (re-enabling immediately if it was ABR-disabled).
- **Combining manual `enabled` with ABR rung state (`js/publish/src/video/encoder.ts`):**
  - Separate `userEnabled = in.enabled` from `abrEnabled` so `effectiveEnabled = userEnabled && abrEnabled && !fatal`.
  - On ABR disable (while `userEnabled && !fatal`):
    - Advertise `{ ...slot.last, enabled: false }` in the catalog without removing the rendition or lowering its advertised max bitrate/dimensions; report `out.active = false` and `out.stats.bitrate = undefined`.
    - Stop encoding and mark `producer.discontinuity()` without encoding the legacy black keyframe (only manual `!userEnabled` emits the black keyframe; pushing an extra keyframe during congestion worsens the queue).
    - Keep `#codec` / `#ceiling` resolved and keep `Moq.Bandwidth.Reservation` open at `#ceiling` even when `demanded` drops to `false` (updating `js/publish/src/video/encoder.ts:436-459`), so `js/net`'s `plan.rejoin(entry)` continuously reports the hypothetical rejoin share without claiming budget from active lower rungs.

### 3. Wire-level uplink probing (`moq-lite-08-wip`)

Browsers expose no congestion-controller probe hook on `WebTransport`. Once the upper rung stops, the session sends only lower rungs and audio, so Chromium's controller becomes application-limited and `getStats().estimatedSendRate` can stay below `boundary` after the uplink recovers. Bytes the relay discards let the estimate rise.

- **Wire (`drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, `js/net`):**
  - Add a unidirectional Padding Stream, type `0x2`, on `moq-lite-08-wip`. That value is free among unidirectional types, which are numbered apart from bidirectional ones (Subscribe is `0x2` there, and the PROBE request stream `0x4`). It carries arbitrary bytes until FIN or reset. The receiver reads and discards them as they arrive, returning flow-control credit, retains nothing, changes no session state, and never forwards them. An endpoint opens at most one at a time, and the receiver resets any beyond that.
  - Use a stream rather than a datagram: `sendOrder` ranks it below all media, a reset withdraws what is still queued, and the peer needs no datagram support. Switch to a datagram type only if the shaped test shows a stream can't raise Chromium's estimate.
  - [moq-dev/moq#6233](https://github.com/moq-dev/moq/pull/6233) had the receiving half, with an interop test, before `moq-lite-07` dropped it. Published versions don't change: never open one below `moq-lite-08-wip`, where the peer resets it.
- **Sender (`js/net`):**
  - The target is the sum of the session's reservation ceilings, as in Rust, so a disabled rung's open reservation counts. Probe only while the estimate is below it and the session delivers less than the estimate (from `Egressed.delivered`), since media that fills the link already teaches the controller.
  - Follow WebRTC's application-limited schedule, as decided for the earlier probe quest on 2026-10-17: a short cluster at twice the estimate, capped at that target, about every 5 s, and a follow-up when one raises the estimate. An exponential backoff to 60 s was rejected then for leaving a recovered link unused.
  - End a cluster at once, resetting the stream, when the estimate falls, the round trip grows past `Budget`'s target, or `Budget` starts draining.
  - Write only a small bounded amount ahead of what is acknowledged, and keep probe bytes out of `Egressed`, so `Budget` never cuts media for the probe's own queue.
  - Expose `Reservation.probed`, mirroring Rust's `bandwidth::Consumer::probed`, so `@moq/publish` never looks at the protocol version.
- **Recovery (`js/publish`):**
  - The disabled rung's live reservation reads its rejoin share. Once that clears `boundary` plus the hysteresis, whether through a probe or on its own, `Control` resumes it at `boundary` and ramps to its ceiling. The catalog says `enabled: true` only then.
  - Rungs recover bottom-up on their own, since the allocator funds the lower rung first.

### 4. In-repo consumer wiring and docs

- **`@moq/room` (`js/room/src/local.ts:242-304`):** Construct `cameraSd` before `cameraHd` and pass `lower: cameraSd.rung()` to `cameraHd`; construct `screenSd` before `screenHd` and pass `lower: screenSd.rung()` to `screenHd`.
- **Docs (`doc/lib/js/publish.md`, `js/publish/README.md`):** Update the multi-rendition simulcast example (`doc/lib/js/publish.md:105-106`) to chain `video/hd` above `video/sd` via `lower: sd.rung()`, documenting step-down and recovery behavior, and that both need `moq-lite-08-wip` and a send estimate.

### 5. Verification

- **Unit tests (`js/publish/src/rate.test.ts`):** Port the `rs/moq-mux/src/rate.rs` test matrix on `@moq/clock`'s `Manual` clock (immediate drop, missing estimate holds, ramp + deadband + ceiling settlement, `lower` boundary disable/resume with 5% hysteresis, quiet-grant deadline recovery, `lower >= max` never disables).
- **Encoder & simulcast tests (`js/publish/src/video/encoder.test.ts`, `js/room/src/local.test.ts`):**
  - Descending track priorities fill lower rungs first under a shared `Moq.Bandwidth.Allocator`.
  - Shrinking grant disables the top rung (`catalog.enabled === false`, `out.active === false`, no black keyframe encoded, live reservation kept) while the lower rung keeps its share.
  - Recovery re-enables the disabled rung after its viewers left (zero demand) once `plan.rejoin` clears `boundary + band(boundary)`, never earlier, and bottom-up in a 3-rung ladder.
  - Without a probe sender (`probed === false`), no rung disables.
  - Closing, failing, or manually disabling the lower rung immediately clears `lower` so the upper rung resumes and never disables.
  - Missing send estimate (`Allocator.unlimited()` / `undefined` estimate) never disables any rung.
  - `@moq/room` `Local` chains `cameraHd` → `cameraSd` and `screenHd` → `screenSd`.
- **Probe tests (`js/net`, `rs/moq-net`):**
  - The schedule on a `Manual` clock: nothing while media fills the estimate or the estimate covers every ceiling, a cluster about every 5 s capped at the target, a follow-up after one that validates, and an early end on a falling estimate or a draining `Budget`.
  - Receivers in both languages discard a long Padding Stream without retaining it, return its credit, and reset a second concurrent one. `moq-lite-07` never carries one.
  - Probe bytes never appear as outstanding media in `Budget`.
- **Shaped-uplink end-to-end check:** Verify through `moq-shaper` (reusing the shaped uplink setup from Browser publishers adapt to their send estimate) in Firefox (which already exposes `estimatedSendRate` by default) and in Chromium (with `--enable-blink-features=WebTransportStats` until stable Chrome exposes `WebTransport.getStats()` by default) that a 2-rung browser publisher sheds the top rung under a step-down so a viewer steps down to SD cleanly, and recovers HD once the link reopens. While the link stays closed, the catalog never re-enables the top rung, and media delay stays within `Budget`'s queueing target.
- Run `just check`, `just drafts check`, `just test interop --all`, and `just test wire-compat`.

Public API: additive `Video.Rung`, `Video.Encoder.rung()`, optional `EncoderProps.lower`, and optional `Broadcast.video(name, { priority })` in `@moq/publish`; additive `Reservation.probed` in `@moq/net`. Wire: a unidirectional Padding Stream on `moq-lite-08-wip`.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - ships `moq-lite-08-wip` in Rust for the Padding Stream
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - ships `moq-lite-08-wip` in `@moq/net` for the Padding Stream

## Closes

- [#13804](https://github.com/moq-dev/moq/issues/13804)

## Related

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `[kixel]` default on independently
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23.x/feedback-bitrate-adaptation.md) - sole-viewer feedback bitrate adaptation (orthogonal to multi-viewer simulcast rung chaining)
