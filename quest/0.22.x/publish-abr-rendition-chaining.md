# [L] Chain browser video renditions for ABR step-down and recovery

## Goal

A congested browser publisher using `@moq/publish` (including `@moq/room`'s camera and screen simulcast pairs) automatically disables higher video renditions its bandwidth grant cannot fund (advertising `enabled: false` in the catalog at `js/hang/src/catalog/video.ts:236`, stopping encode, and protecting lower renditions' share so viewers step down cleanly) and safely probes and re-enables disabled renditions with hysteresis once uplink capacity recovers, mirroring Rust's `Policy::lower` / `Options::lower` / `Producer::rung` design.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) with zero wire protocol changes (no padding stream `0x2`, which was removed from `moq-lite-07` and deleted on 2026-12-07) unless the maintainer picks the `0.23` wire-probing option under `## Waiting`; single-viewer feedback bitrate adaptation remains separate in [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` on [#13804](https://github.com/moq-dev/moq/issues/13804)): ✅ plan a separate `[L]` quest for JS ABR rendition chaining mirroring Rust's `lower` API alongside `[S]` even video dimensions (rejected: planning even dimensions only and leaving apps to toggle `enabled` manually).

Historical context: `js/publish` already advertises `enabled: false` in the catalog (`js/publish/src/video/encoder.ts:806-813`), and `js/net`'s `Allocator` already computes an unwatched reservation's hypothetical rejoin slice via `plan.rejoin(entry)` (`js/net/src/bandwidth.ts:201-208`). Wire padding stream `0x2` was removed before `moq-lite-07` froze (2026-11-16) and the prior `probe-padding` / `probe-rung-disable-js` quests were deleted on 2026-12-07 because the maintainer rejected wire padding streams (see [Probe up to a target bitrate](/quest/parked/probe/README.md)). Earlier on 2026-11-07 the maintainer settled mirroring `moq_mux::rate::Policy`'s constants (`(max + 2 * lower) / 3`, 5% hysteresis, 4 s ramp) with no extra rate-policy knob.

### 1. Shared rate-control state machine (`js/publish/src/rate.ts`)

Mirror `rs/moq-mux/src/rate.rs` using `@moq/clock` (`Instant`, `Duration`) so all transitions are deterministic under `Manual` clock:

- Constants: `HYSTERESIS = 20` (5% deadband), `RAMP = Duration.secs(4)` (25%/s recovery ramp), `RETRY = Duration.millis(200)`.
- `Policy`: `{ max: number; min?: number; lower?: number }` (`min` defaults to `Math.floor(max / 10)`).
- Band boundary: when `lower !== undefined && lower < max`, `boundary = Math.floor((max + 2 * lower) / 3)` (exact parity with `rs/moq-mux/src/rate.rs:94-99`); `lower >= max` leaves no band and never disables.
- `Target`: `{ kind: "enabled"; bitrate: number } | { kind: "disabled" }`.
- `Control`:
  - Drops apply immediately; raises ramp at 25%/s subject to the 5% deadband (exempt when settling directly onto `max`).
  - Disables below `boundary` only when probing/recovery is active (`probed === true`), resuming at `boundary` once the grant clears `Math.min(max, boundary + Math.floor(boundary / HYSTERESIS))` and ramping from `boundary` via `deadline()` timers.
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

### 3. Browser bandwidth probing and recovery (recommended: periodic trial re-enable)

Browsers expose no QUIC congestion-controller probe hook on `WebTransport`, `moq-lite-07` has no padding stream, and unsubscribed tracks transmit zero bytes over `moq-lite`. Once an upper rung disables and viewers leave it, the browser only sends lower rungs + audio, so Chromium's QUIC congestion controller can become application-limited and keep `WebTransport.getStats().estimatedSendRate` pinned below `boundary` even after the uplink recovers.

Handle recovery through two complementary paths without any wire changes:

1. **Passive grant recovery:** Whenever `Budget` (`js/net/src/connection/budget.ts`) climbs back after draining a queue or `estimatedSendRate` rises on its own, the disabled rung's live unwatched `Reservation` (`plan.rejoin`) clears `boundary + band(boundary)` and `Control` resumes it immediately at `boundary`, ramping up to `ceiling`.
2. **Periodic trial re-enable (optimistic media probing):**
   - Active only when a send estimate exists (`reservation.peek() !== undefined`), `userEnabled && !fatal`, and the `lower` rung is itself enabled (**bottom-up ladder recovery**: in a 3-rung ladder, `1080p` never probes while `720p` is ABR-disabled).
   - Schedule a trial after an exponential backoff interval (`10 s` initial, doubling per failed trial up to `60 s`, reset on a successful recovery or natural grant rise).
   - **Trial execution:** Flip `enabled: true` in the catalog and encode capped at `boundary` (not full `ceiling`) at the rung's lower track priority (`lower.priority - 1`), holding a short observation window (e.g. `2.5 s`, long enough for `Budget`'s `500 ms` standing-queue window and multiple `100 ms` `getStats()` ticks). During the window, ignore the pre-trial app-limited estimate so the trial can generate uplink traffic, while watching `Reservation.rate` for congestion.
   - **Fast congestion abort:** If `Reservation.rate` drops below the pre-trial slice (past the 5% deadband, or to `0` when `Budget` enters `"draining"` and cuts total budget while higher-priority `lower` keeps its ceiling), abort immediately, disable (`enabled: false`), and double the backoff (`10 s` up to `60 s`).
   - **Window settlement and post-promotion grace:**
     - If a subscriber attached and the observation window ended with no congestion abort, promote to `Enabled` and reset backoff: a trial capped at `boundary` (especially on a calm scene in quantizer mode) cannot be relied on to push an app-limited congestion controller above `audio + lower + 1.05 * boundary`.
     - After trial promotion, keep ignoring the pre-trial app-limited estimate for the disable decision while ramping smoothly from `boundary` toward `ceiling` (so calm recovered streams stay on HD instead of flapping), and re-arm normal `Control` disable evaluation once either `Reservation.rate` catches up past `boundary + band(boundary)` or a congestion cut drops `Reservation.rate` below the pre-trial slice (which immediately disables and doubles backoff).
     - If no subscriber attached during the trial (no viewer wanted this rung, so zero wire bytes probed the link), re-disable without doubling backoff so a future viewer or natural grant rise is not penalized.

### 4. In-repo consumer wiring and docs

- **`@moq/room` (`js/room/src/local.ts:242-304`):** Construct `cameraSd` before `cameraHd` and pass `lower: cameraSd.rung()` to `cameraHd`; construct `screenSd` before `screenHd` and pass `lower: screenSd.rung()` to `screenHd`.
- **Docs (`doc/lib/js/publish.md`, `js/publish/README.md`):** Update the multi-rendition simulcast example (`doc/lib/js/publish.md:105-106`) to chain `video/hd` above `video/sd` via `lower: sd.rung()`, documenting step-down and recovery behavior.

### 5. Verification

- **Unit tests (`js/publish/src/rate.test.ts`):** Port the `rs/moq-mux/src/rate.rs` test matrix on `@moq/clock`'s `Manual` clock (immediate drop, missing estimate holds, ramp + deadband + ceiling settlement, `lower` boundary disable/resume with 5% hysteresis, quiet-grant deadline recovery, `lower >= max` never disables).
- **Encoder & simulcast tests (`js/publish/src/video/encoder.test.ts`, `js/room/src/local.test.ts`):**
  - Descending track priorities fill lower rungs first under a shared `Moq.Bandwidth.Allocator`.
  - Shrinking grant disables the top rung (`catalog.enabled === false`, `out.active === false`, no black keyframe encoded, live reservation kept) while the lower rung keeps its share.
  - Passive grant recovery re-enables the disabled rung after its viewers left (zero demand) once `plan.rejoin` clears `boundary + band(boundary)`.
  - App-limited recovery via trial re-enable: probes after backoff at `boundary`, promotes when a subscriber attaches and the window finishes without a congestion abort (even when an app-limited estimate stays below `boundary + band(boundary)` on a calm scene), ramps toward `ceiling` while post-promotion grace holds until the estimate catches up or a congestion cut hits, aborts immediately and doubles backoff on an actual congestion cut, re-disables without doubling backoff when zero subscribers attach, and enforces bottom-up order in a 3-rung ladder.
  - Closing, failing, or manually disabling the lower rung immediately clears `lower` so the upper rung resumes and never disables.
  - Missing send estimate (`Allocator.unlimited()` / `undefined` estimate) never disables any rung.
  - `@moq/room` `Local` chains `cameraHd` → `cameraSd` and `screenHd` → `screenSd`.
- **Shaped-uplink end-to-end check:** Verify through `moq-shaper` (reusing the shaped uplink setup from [Browser publishers adapt to their send estimate](/quest/parked/probe/browser-send-estimate.md)) in Firefox (which already exposes `estimatedSendRate` by default) and in Chromium (with `--enable-blink-features=WebTransportStats` until stable Chrome exposes `WebTransport.getStats()` by default) that a 2-rung browser publisher sheds the top rung under a step-down so a viewer steps down to SD cleanly, and recovers HD once the link reopens.
- Run `just check` (including `just api-diff --deny` to verify strict additive compatibility).

Public API: additive `Video.Rung`, `Video.Encoder.rung()`, optional `EncoderProps.lower`, and optional `Broadcast.video(name, { priority })` in `@moq/publish`. Wire: none (under the recommended trial re-enable design).

## Waiting

- Maintainer: Choose the browser bandwidth-probing mechanism so a disabled higher rendition can recover when Chromium's WebTransport congestion controller is app-limited (padding stream `0x2` was removed from `moq-lite-07` and `probe-padding` was deleted on 2026-12-07).
  - Periodic trial re-enable (optimistic media probing) (Recommended) - zero wire changes, ships additively in `0.22.x`, probes bottom-up at `boundary` with descending track priority, `Budget`-backed fast abort, and exponential backoff (`10 s → 60 s`); trades a brief viewer trial subscription during failed probes on a still-congested link.
  - Wire-level probe stream or datagram in `0.23` (`moq-lite-08-wip`) - probes uplink without flipping catalog `enabled: true`, avoiding viewer churn on a still-congested link, at the cost of reviving wire probing that was previously removed and moving this quest to `0.23`.
- Maintainer: Choose the `@moq/publish` public API shape for chaining a higher `Video.Encoder` above a lower rendition.
  - `encoder.rung(): Video.Rung` + `EncoderProps.lower?: Video.Rung` + `Broadcast.video(name, { priority })` (Recommended) - mirrors Rust's `Producer::rung()` / `Options::lower` (`rs/moq-video/src/encode/producer.rs`), keeps `Rung` watch-only and decoupled from the full `Encoder` class, fixes track priority at construction, and stays additive in `0.22.x`.
  - Pass the lower `Video.Encoder` directly via `EncoderProps.lower?: Video.Encoder` - slightly shorter call site (`lower: sd`), but couples chaining to the concrete `Encoder` class and diverges from Rust's `Rung` handle.

## Closes

- [#13804](https://github.com/moq-dev/moq/issues/13804)

## Related

- [Align browser video dimensions to even pixels](/quest/0.22.0/publish-even-video-dimensions.md) - sibling `[S]` quest from `#13804`
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - sole-viewer feedback bitrate adaptation (orthogonal to multi-viewer simulcast rung chaining)
- [Probe up to a target bitrate](/quest/parked/probe/README.md) - prior probe epic recording the 2026-12-07 deletion of wire padding probes
- [Browser publishers adapt to their send estimate](/quest/parked/probe/browser-send-estimate.md) - Chrome `WebTransport.getStats()` `estimatedSendRate` shaped-uplink verification
- [Drain old video track whole on codec identity change](/quest/0.22.0/publish-video-codec-change-drain.md) - also edits `js/publish/src/video/encoder.ts` and `js/publish/src/broadcast.ts`
