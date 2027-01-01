# [M] Adapt video resolution in moq-video

## Goal

When a `moq-video` `encode::Producer` is the lowest or sole active rendition on an in-band parameter-set track (`avc3`, `hev1`, or `av01`), adaptively step its encoded resolution down under sustained low-BPP bandwidth grants (and recover step-by-step with hysteresis when the grant returns) in-place on the same MoQ track without track rotation (`VideoConfig::same_identity` preserved), aspect-ratio distortion, keyframe oscillation, color-space mismatch, Matroska recording corruption, or audio starvation, with mid-stream Dynamic Resolution Change (DRC) playback verified across native decoders.

Non-goals:

- Scaling upper simulcast rungs while a lower `Options::lower` rung is live (upper rungs continue disabling via `rate::Policy::lower` so viewers step down cleanly).
- Mid-track resolution changes on out-of-band `avc1`/`hvc1` or CMAF init-segment tracks.
- Public API or wire changes (`Public API: none. Wire: none.`).
- Changing `moq-mux::rate::Policy` congestion headroom globally (tracked separately in [#15155](https://github.com/moq-dev/moq/issues/15155)).

## Plan

Implements the Rust half of [adaptive-video-resolution](/quest/0.23.x/adaptive-video-resolution/README.md) across `rs/moq-video` and `rs/moq-mux`.

### 1. Preserve same-track identity across in-band resolution steps and guard MKV export (`rs/moq-mux`, `rs/moq-video`)

**Verified root cause on `origin/main`:** `hang::catalog::VideoConfig::same_identity` (`rs/hang/src/catalog/video/mod.rs:512-520`, enforced by `check_identity` in `rs/moq-mux/src/catalog/tracks.rs:513-521` and `Catalog::publish` in `rs/moq-mux/src/codec/video.rs:422-463`) requires `self.codec == other.codec`, which includes H.264 `level`, H.265 `level_idc`, and AV1 `level`. Reopening a native encoder at `640×360` or `480×270` emits an inline SPS / sequence header with a lower level than the `1280×720` ceiling probe. When `h264::Import::configure_from_sps` (`rs/moq-mux/src/codec/h264/import.rs:265-276, 310-335`), `h265::Import::configure_from_sps` (`rs/moq-mux/src/codec/h265/import.rs:263-275`), or `av1::Import::configure_from_seq` (`rs/moq-mux/src/codec/av1/import.rs:140-156`) publishes that lower-level config through `Catalog::publish`, `same_identity` fails and mints a fresh MoQ track (`video/1`, `video/2`, ...) on every downscale/upscale step (`Producer::follow_track` at `rs/moq-video/src/encode/producer.rs:732`).

**Fix (no new public `moq-mux` API; matches `drafts/draft-lcurley-moq-hang.md:155` and `@moq/publish`'s ceiling model):**

- In `moq-mux`'s internal `codec::video::Catalog::publish` (`rs/moq-mux/src/codec/video.rs:422-463`), apply ceiling-level preservation for in-band tracks (`in_band: true` / AV1, `description: None`, non-CMAF) whenever a subsequent inline SPS / sequence header stays **within** the already-published track's declared codec ceiling:
  - Same codec family, profile, constraints, tier, bit depth, chroma/color-config, `interlaced`, `display_aspect`, and `level <= published_level`.
  - When all hold, retain the published ceiling `codec` (including ceiling `level`) so `same_identity` remains `true` and the track never rotates. Retain ceiling `coded_width`/`coded_height` as well when the track was pre-seeded with a ceiling `VideoHint` (`hint.codec.is_some()` and `hint.coded_width`/`hint.coded_height` present, as `moq-video::encode::Publisher` sets in `rs/moq-video/src/encode/publisher.rs:12-29`) and the new size stays `<= published`, matching `@moq/publish`'s ceiling-probe catalog model with zero new cross-crate public API; non-seeded ingest streams (TS, RTMP, WHIP) continue updating `coded_width`/`coded_height` in place on permanent downsizes so `expected_bitrate` stays accurate when no `bitrate` is declared.
  - Same-codec growth past the published size updates `coded_width`/`coded_height` in place (raising the ceiling, since `same_identity` does not compare size), whereas any genuine identity break (different profile/constraints/tier/bit-depth/interlaced/display-aspect, or `level > published_level`, such as a capture source reopening at a higher-level native mode) fails `same_identity` and rotates tracks cleanly as today.
  - If DRC verification on any H.264/H.265 decoder backend reveals a decoder that rejects a lower inline `level_idc` inside a ceiling-level track, also pin the emitted SPS `level_idc` to the ceiling level (reusing the `kodecs_h264::Sps` Annex-B rewrite pattern in `rs/moq-video/src/encode/backend/sps_color.rs:1-140`, keeping `max_num_reorder_frames = 0` intact).
- **Guard `mkv::Export` against silent corruption (`rs/moq-mux/src/container/mkv/export.rs:304, 716-733, 1366-1393`):**
  - For `avc3`/`hev1` tracks, `mkv::Export` strips keyframe parameter sets and writes `CodecPrivate` once in the header, currently checking `same_decoder(declared, &entry)` only when `track.moved` is true (`export.rs:724-733`).
  - Mirror `fmp4::Export` (`rs/moq-mux/src/container/fmp4/export.rs:1600-1615`): for H.264/H.265 tracks only, on every video keyframe after `source.refresh_description()` (`rs/moq-mux/src/container/source.rs:1245`), compare the refreshed codec record (`source.description()`) against the declared `CodecPrivate` in `track.entry` and return `Err(Error::TrackChanged(name))` if the record changed, while keeping full `same_decoder` (`PixelWidth`/`PixelHeight`/`Colour`) checks restricted to `track.moved` so VP8/VP9 in-place resizes and in-place HDR colour updates continue recording cleanly.

### 2. Pure BPP and hysteresis scaler (`rs/moq-video/src/encode/scale.rs`)

- Implement the shared pure state machine defined in [README.md](/quest/0.23.x/adaptive-video-resolution/README.md) on `kio::clock::Instant` / `Duration`:
  - Deduplicated, aspect-preserving (`<= 2%` aspect error) aligned scale ladder `[1/1, 3/4, 1/2, 3/8, 1/4]` from native `(config.width, config.height)`, floored at `>= 160×90` and compatible with `Size::validate`.
  - Exact integer cross-multiplication against ceiling-bounded codec-normalized thresholds: `down_bps(i)` (`0.045` bpp / `0.50` ceiling cap, `2 s` hold), `land_bps(i)` (`0.060` bpp / `0.68` ceiling cap, direct jump to highest viable rung), `up_bps(i)` (`0.075` bpp / `0.85` ceiling cap, `6 s` hold, single-step recovery), and `4 s` minimum IDR cooldown between transitions. A grant `>= ceiling` is never a squeeze.
  - Hold current scale on `None` grant (`Allocator::unlimited()`), and reset cleanly to native `1x` on unwatched `rest()` (`producer.rs:832-844`), `Producer::configure` (`producer.rs:514-540`), or track discontinuity/reopen.

### 3. `encode::Producer` adaptive reopen, color preservation, and rate composition (`rs/moq-video`, `rs/moq-mux`)

- **Lowest or sole rendition gate (`rs/moq-video/src/encode/producer.rs:138, 286, 348, 766`):**
  - Activate adaptive resolution only when `self.lower` is absent or its lower rung has ended (`self.lower.as_ref().and_then(|l| l.ceiling(&kio::Waiter::noop())).is_none()`). While a lower simulcast rung is live, stay at native `1x` resolution so `Options::lower` / `rate::Policy::lower` disables the upper rung cleanly.
  - Gate strictly to in-band parameter-set tracks (`Codec::H264` `.avc3`, `Codec::H265` `.hev1`, `Codec::Av1` `.av01` with `description: None` and non-CMAF container).
- **Clean encoder reopen, sink-cap clamping, and frame scaling (`producer.rs:419-460, 846-955`, `encoder.rs:440-460, 849-895`):**
  - Keep `self.config` (native dimensions and ceiling bitrate), `self.ceiling`, and `self.reservation` pinned at the native ceiling so `Allocator` and probing continue offering recovering capacity and upper rungs (if any) read the true native ceiling via `Producer::rung()`.
  - When a resolution transition fires during `Producer::follow` / before encoding the next frame:
    1. Drain and close the current `Sink` (`self.drain(sink).await`) so no frames drop or reorder.
    2. Build the scaled `Config` from `self.config` with the new `(width, height)`, **explicitly pinning `color = Some(self.config.resolved_color())`** (preventing `Error::ColorMismatch` in `rs/moq-video/src/encode/encoder.rs:885` when scaling a `>576`-line BT.709 source down to `<=576` lines where `Color::infer` would otherwise guess BT.601), enabling `resize = Some(self.config.resize.clone().unwrap_or_default())` so `Encoder::encode` (`encoder.rs:869-875`) scales native-size inputs on CPU or GPU (preserving external Vulkan `input` scaling), and opening at `sink_ceiling = ceiling.min(target.max(default_bitrate(scaled_size, framerate, codec)))` then applying `sink.set_bitrate(target.min(sink_ceiling))` (keeping cold-start IDRs small while respecting `openh264`'s opening-rate ceiling in `rs/moq-video/src/encode/backend/openh264.rs` and `Producer::set_bitrate`'s docs at `producer.rs:451-455`).
    3. Track `sink_ceiling` on the open `Sink` and clamp live `sink.set_bitrate(bitrate.min(sink_ceiling))` while downscaled (keeping `self.target` / `grant` tracking the full unclamped rate). Without this clamp, a recovering `4 Mbps` grant ramping past a `320×180` `openh264` sink's ~`398 kbps` opening cap would fail `set_bitrate` and warn/retry every `200 ms` (`rate::RETRY`) throughout the `6 s` step-up hold.
    4. If `Sink::open` rejects a downscaled size (`Error::BelowMinimum`, alignment, or backend refusal), clamp the scaler's minimum supported rung above that size and keep encoding cleanly without failing the live track.
    5. The reopened `Sink`'s first output is an IDR carrying inline parameter sets that starts a fresh MoQ group on the **same** track.
- **Composition with `moq_mux::rate::Policy` and [#15155](https://github.com/moq-dev/moq/issues/15155) (`rs/moq-mux/src/rate.rs:50-100, 217-232`):**
  - While `policy.max` stays at the native ceiling, allow the active `policy.min` floor to scale down with the active encoded rung (e.g. `native_min.min(scaled_typical_bitrate / 10)`) so a 720p rendition scaled down to 270p/180p is never stuck at 720p's `398 kbps` (`max / 10`) floor on a `300 kbps` link.
  - Fix `Control::set_policy` (`rs/moq-mux/src/rate.rs:217-232`) so updating `policy.min` alone preserves the current `target`, `applied`, and `deadline` (clamping `target` only if outside `[min, max]`) rather than resetting via `Control::new(policy)` back to `policy.max`.

### 4. Decoder DRC verification and backend gating (`rs/moq-video/src/decode/`)

- Verify end-to-end mid-stream DRC playback (`encode::Producer` -> MoQ track -> `decode::Decoder`) across `1280×720 -> 640×360 -> 480×270 -> 640×360 -> 1280×720` on the same track with software decoders (`kodecs-h264`, extending `rs/moq-video/src/decode/backend/kodecs_h264/test.rs:441` into a full `Producer` + `Decoder` roundtrip) and on hardware decoders where available (`nvdec`, `vaapi`, `videotoolbox`, `mediafoundation`, `v4l2`, `mediacodec`).
- Explicitly gate or fall back on any encoder backend that cannot reopen cleanly at downscaled sizes or any decoder backend that fails mid-stream DRC, documenting the verified backend matrix in tests.

### 5. Verification

- **Pure scaler unit tests (`rs/moq-video/src/encode/scale.rs`):**
  - Run the exact same deterministic test-vector table as [js.md](/quest/0.23.x/adaptive-video-resolution/js.md) on mocked `kio` time: aligned ladder (`align = 2` and `align = 16` with `<= 2%` aspect-ratio check), uncongested ceiling-clamped rows (`1440p30`, `4K30`, `720p30` at `1 Mbps` cap), `2 s` step-down hold + exact direct jumps (`700 kbps` -> `640×360`, `300 kbps` -> `480×270`, `200 kbps` -> `320×180`), `< 2 s` transient rejection, `up_bps`/`down_bps` deadband and hold-time hysteresis rejecting oscillation, `6 s` single-step recovery, `4 s` IDR cooldown, and `None` grant holding scale.
  - **Negative control:** assert oscillation occurs on the jittering-grant trace when hold-time hysteresis or deadband is disabled.
- **Same-track identity, MKV export, and `Producer` tests (`rs/moq-video/src/encode/producer/test.rs`, `rs/moq-mux/src/codec/video.rs`, `rs/moq-mux/src/container/mkv/`):**
  - **Negative control (same-track identity):** prove that without ceiling-level pinning, publishing a lower-level inline SPS (e.g. `level 0x15` under an `avc3.64001f` track) fails `VideoConfig::same_identity` and rotates to `video/1`, whereas with ceiling-level pinning the track name stays `video`, `Producer::demand().name()` never changes, and catalog ceiling metadata stays stable across `720p -> 360p -> 270p -> 720p`.
  - Verify genuine identity breaks (profile change, level *above* ceiling, out-of-band `avc1` / CMAF) still rotate tracks as before.
  - **MKV export safety test (`rs/moq-mux/src/container/mkv/`):** feed a same-track in-place `avc3` resolution step into `mkv::Export` and assert it fails cleanly with `Error::TrackChanged` rather than silently stripping the new SPS behind the 720p `CodecPrivate` (with a negative control confirming it would have silently emitted corrupt samples without the H.264/H.265 keyframe `CodecPrivate` check); also add a VP8 in-place resize test proving VP8 continues recording across same-track resolution changes without failing `TrackChanged`.
  - Verify `Producer` with mocked `kio` time + probe/software encoder (`openh264` / `kodecs-h264`):
    - Steps down under sustained `700 kbps` (`640×360`) and `300 kbps` (`480×270`) grants on a `1280×720` BT.709 source without `Error::ColorMismatch`, stays on the same track, keeps `Reservation` ceiling at native bitrate, drops below `398 kbps` on `300 kbps` link without `Control::set_policy` jumping target to `max`, clamps `sink.set_bitrate` to `sink_ceiling` on recovery so `openh264` never logs `set_bitrate` failures during the `6 s` hold, and recovers step-by-step when bandwidth returns.
    - Upper simulcast rung with live `Options::lower` never downscales (sheds via `Disabled` instead); if the lower rung drops, the surviving rung becomes lowest and activates adaptive scaling.
    - Multi-track `Allocator` test with audio + video confirms audio bitrate and priority are untouched while video scales down and recovers.
  - End-to-end DRC decode test (`Producer` -> `Decoder`) verifying every decoded frame before, during, and after downscale/upscale decodes cleanly with expected output dimensions (`1280×720`, `640×360`, `480×270`, `1280×720`) and monotonic timestamps on a single MoQ track.
- Run `just check` and `just test rs` (covering `moq-mux`, `moq-video`, and `hang`).

Public API: none. Wire: none.

## Closes

- [#15159](https://github.com/moq-dev/moq/issues/15159)

## Related

- [Adapt video resolution in @moq/publish](/quest/0.23.x/adaptive-video-resolution/js.md) - JS counterpart sharing the same BPP/hysteresis policy and test vectors
- [#15155](https://github.com/moq-dev/moq/issues/15155) - `moq-mux::rate::Policy` congestion headroom and lower floor (complements adaptive resolution on sub-400 kbps links)
