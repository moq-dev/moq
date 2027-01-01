# [M] Adapt video resolution in @moq/publish

## Goal

When a `@moq/publish` `Video.Encoder` is the lowest or sole active rendition on an in-band parameter-set track (`avc3`, `hev1`, or `av01`), adaptively step its encoded resolution down under sustained low-BPP bandwidth grants (and recover step-by-step with hysteresis when the grant returns) in-place on the same MoQ track beneath its probed ceiling catalog metadata, without track rotation, aspect-ratio distortion, keyframe oscillation, or audio starvation.

Non-goals:

- Scaling upper simulcast rungs that have a live lower rendition (those continue shedding via `lower` chaining in [publish-abr-rendition-chaining.md](/quest/0.23.x/publish-abr-rendition-chaining.md)).
- Changing resolution on out-of-band parameter-set tracks (`avc1`, `hvc1`, or CMAF init tracks) or codecs outside the `avc3`/`hev1`/`av01` gate.
- Exposing public API knobs or changing wire/catalog schemas (`Public API: none. Wire: none.`).

## Plan

Implements the JS half of [adaptive-video-resolution](/quest/0.23.x/adaptive-video-resolution/README.md), building on merged backlog-reset / canvas-scaling work ([#14964](https://github.com/moq-dev/moq/pull/14964), `bca18941c4`) and `Video.Encoder`'s existing ceiling-probe catalog model (`js/publish/src/video/encoder.ts:947-978`).

### 1. Pure BPP and hysteresis scaler (`js/publish/src/video/scale.ts`)

- Implement the shared pure state machine defined in [README.md](/quest/0.23.x/adaptive-video-resolution/README.md) on `@moq/clock` (`Instant`, `Duration`) so every timer and transition is deterministic under `Manual` clock:
  - Build the deduplicated, aspect-preserving (`<= 2%` aspect error) aligned scale ladder `[1/1, 3/4, 1/2, 3/8, 1/4]` from the rendition's native unscaled size using the resolved `align` (`2` or `16`, never passing `undefined` into alignment math), floored at `>= 160×90`.
  - Evaluate ceiling-bounded, codec-normalized BPP thresholds via exact integer arithmetic: `down_bps(i)` (`0.045` bpp capped at `0.50` of ceiling-scaled rate, `2 s` hold), `land_bps(i)` (`0.060` bpp capped at `0.68`, direct jump to highest viable rung), `up_bps(i)` (`0.075` bpp capped at `0.85`, `6 s` hold, single-step recovery), and a `4 s` minimum IDR cooldown between transitions. A grant `>= ceiling` is never a squeeze.
  - Hold current scale while a live reservation has no estimate (`undefined`, e.g. `Allocator.unlimited()` or WebSocket fallback), and expose `reset()` for demand loss, manual disable, capture replacement, or native dimension change.

### 2. Codec, alignment-probe, and lowest-rendition gates (`js/publish/src/video/encoder.ts`)

- **In-band codec gate:** Gate adaptive resolution strictly to reported codecs carrying in-band parameter sets (`avc3.*`, `hev1.*`, `av01.*`) with no out-of-band `description` and non-CMAF container (`catalog.container.kind !== "cmaf"`). Out-of-band `avc1.*` / `hvc1.*` and CMAF tracks skip adaptive scaling and remain at their native fitted dimensions.
- **Lowest or sole active rendition gate:** Enable adaptive resolution only when this encoder has no live lower rendition. Today `EncoderProps` has no `lower` rung (every encoder is sole); when [publish-abr-rendition-chaining.md](/quest/0.23.x/publish-abr-rendition-chaining.md) adds `EncoderProps.lower?: Video.Rung`, gate strictly on `lower === undefined || lower.ceiling.peek() === undefined` (matching Rust `rs.md`; never `!lower.enabled.peek()`, because an ABR-disabled middle rung in a 3-rung ladder still has a live ceiling while the bottom rung serves, whereas close/failure/manual disable clears `lower.ceiling`). Reactively reset scale back to native `1x` if a lower rung has a live ceiling.
- **Alignment probe for mod-16 ceilings (`encoder.ts:1087-1109, 1187-1191`):** When the ceiling is already a multiple of 16 (such as `1280×720`), `#bestCodec` leaves `detected.align === undefined` and `#runAlignment` currently only probes if `#dimensions` is uneven. Trigger `#runAlignment` proactively when an adaptive-eligible encoder first observes a below-`down_bps` grant (so the probe finishes during the `2 s` hold) or whenever the scaler has a non-mod-16 candidate rung; use `align = 16` conservatively until `detected.align` resolves, then rebuild the ladder at `align = 2` if supported (`960×540`, `640×360`, `480×270`, `320×180`).

### 3. In-place keyframe-boundary reconfiguration, ceiling preservation, and demand reset (`js/publish/src/video/encoder.ts`, `js/publish/src/video/quantizer.ts`)

- **Preserve catalog and reservation ceiling (`encoder.ts:947-978, 985-1035, 1045-1082`):**
  - Keep `#runCatalog`, `#runCodec`, and `#ceiling` (and `claim.reservation.update(bitrate)` at `encoder.ts:1066-1079`) anchored to the **unscaled** native dimensions (`fit(dimensions, detected.config, align)`). Downscaling encoded dimensions must never re-probe (`#runCodec`), alter catalog `codedWidth`/`codedHeight`/`bitrate`/`codec`, rotate tracks, or shrink the `Bandwidth.Reservation` ceiling (shrinking the reservation would lock out bandwidth recovery).
- **Reset on demand drop (`encoder.ts:446-473`):**
  - When subscriber demand drops (`!demanded`) and the reservation closes while the encoder keeps encoding for the cache, reset the adaptive scaler back to native `1x` (taking effect cleanly at the next keyframe boundary) so cached backlog and future viewers joining on a healthy link start at full native resolution instead of climbing back from 180p. Hold scale only while an active reservation reports `undefined` estimate.
- **Clean keyframe-boundary reconfiguration (`encoder.ts:640-705, 775-845`):**
  - Apply adaptive dimension changes cleanly on a keyframe boundary inside the encode loop (not via an asynchronous mid-GOP `encoder.configure()` race): when the scaler's target size differs from `configured` (`configured.width !== target.width || configured.height !== target.height`) and the IDR cooldown allows, reconfigure the `VideoEncoder` with `{ ...configured, width: target.width, height: target.height, bitrate }` (omitting `bitrate` in quantizer mode), mark `resized = true` (`encoder.ts:646`) so `keyFrame = true` (`encoder.ts:825`) opens a fresh group carrying the new in-band parameter sets, and record the transition timestamp.
  - Reuse the existing `OffscreenCanvas` scaler (`resizer()` at `encoder.ts:697-701, 1387-1396`) whenever `scales(frame, size)` is true during adaptive downscaling (rather than waiting for Chrome's internal scaler to emit a spurious keyframe on bitrate retune at `encoder.ts:614`).
  - **Quantizer complexity rescaling (`js/publish/src/video/quantizer.ts:105-120`):** When running in `bitrateMode: "quantizer"` and stepping dimensions from `oldPixels` to `newPixels`, rescale `Quantizer`'s extrapolated `#key` and `#delta` complexity estimates proportionally by `newPixels / oldPixels` so the first downscaled keyframe is not crushed by stale 720p complexity estimates, and the first upscaled keyframe does not overshoot the bucket.
  - **Composition with `#14964` (`bca18941c4`) and `encoder-target-latency.md`:**
    - A backlog `cuts` reset (`encoder.ts:547-564`, firing after ~`500 ms`) does **not** bypass the `2 s` step-down hold: if a cut fires before the `2 s` hold elapses, it emits a normal recovery keyframe at the current size; only if a step-down is **already due** (hold and cooldown elapsed) when `this.#cut` triggers a keyframe does the encode loop combine the resize onto that same keyframe instead of emitting a second IDR.
    - Because adaptive scaling reads the post-`Budget` reservation grant, [encoder-target-latency.md](/quest/0.23.x/encoder-target-latency.md)'s rolling window naturally defers grant cuts for short dips within `targetLatency`, preventing premature resolution drops.
  - Reset adaptive scale state on manual disable, capture swap (`seenFanout` change), or native source dimension change (`#dimensions` update).

### 4. Verification

- **Pure scaler unit tests (`js/publish/src/video/scale.test.ts`, `@moq/clock` `Manual` clock):**
  - Verify the shared Rust/JS test-vector table: aligned ladder derivation (`align = 2` and `align = 16` with `<= 2%` aspect-ratio check, minimum floor, deduplication), uncongested ceiling-clamped rows (`1440p30`, `4K30`, and `720p30` with `maxBitrate = 1 Mbps` staying native at ceiling and recovering fully), step-down after `2 s` hold with exact direct jumps (`700 kbps` -> `640×360`, `300 kbps` -> `480×270`, `200 kbps` -> `320×180`), no step-down on `< 2 s` transient dip, hold-time hysteresis and `up_bps > down_bps` deadband preventing oscillation on a jittering grant, single-step recovery after `6 s` hold, `4 s` IDR cooldown blocking rapid consecutive transitions, and live-reservation `undefined` grant holding current scale.
  - **Negative control:** assert that removing hold-time hysteresis or setting `up_bps == down_bps` causes repeated oscillation on the jittering-grant trace.
- **Encoder integration tests (`js/publish/src/video/encoder.test.ts`, `@moq/clock` `Manual` clock):**
  - Sustained low grant (`700 kbps` -> `640×360`, `300 kbps` -> `480×270` on `1280×720@30fps` `avc3`) triggers alignment probing on a mod-16 ceiling (`1280×720`), steps encoded `VideoEncoderConfig` dimensions down on a clean keyframe boundary, scales input frames via `resizer()`, keeps the exact same track and catalog ceiling (`codedWidth`/`codedHeight`/`bitrate`/`codec` unchanged, no track rotation), keeps `Reservation` ceiling at native bitrate, and recovers back to `1280×720` step-by-step once the grant returns.
  - Unwatched demand-drop test: last viewer leaves while downscaled at `320×180` -> reservation closes -> encoder resets back to native `1280×720` for cached encoding rather than staying stuck at `320×180`.
  - Quantizer-mode test verifying `Quantizer` rescales complexity cleanly across downscale/upscale without bucket stalls or QP spikes.
  - Non-lowest simulcast rung test (including a 3-rung scenario where a lower rung is ABR-disabled with a live `ceiling` vs closed with `ceiling === undefined`) verifying upper rungs stay at native resolution whenever `lower.ceiling !== undefined`.
  - Out-of-band `avc1` / CMAF gate test verifying resolution stays locked at native dimensions.
  - Multi-track allocator test with audio + video verifying audio grant and priority remain completely untouched while video scales down and recovers.
  - Backlog-reset (`cuts`) interaction test: a cut at `500 ms` (before the `2 s` hold) emits a native recovery keyframe without breaking the `2 s` hold, whereas a cut firing once a step-down's `2 s` hold has elapsed combines into one keyframe.
- Run `just check` (Biome, TypeScript typecheck, and `@moq/publish` Vitest suite).

Public API: none. Wire: none.

## Related

- [Chain browser video renditions for ABR step-down and recovery](/quest/0.23.x/publish-abr-rendition-chaining.md) - upper simulcast rungs shed via `lower` chaining; adaptive resolution activates only on the lowest or sole active rung
- [Adapt publisher encoder bitrate over a configured target latency](/quest/0.23.x/encoder-target-latency.md) - delays `Budget` grant cuts within `targetLatency`, which naturally paces adaptive downscaling
- [Adapt video resolution in moq-video](/quest/0.23.x/adaptive-video-resolution/rs.md) - Rust counterpart sharing the same BPP/hysteresis policy and test vectors
- [#15159](https://github.com/moq-dev/moq/issues/15159) - source issue (closed by [rs.md](/quest/0.23.x/adaptive-video-resolution/rs.md))
