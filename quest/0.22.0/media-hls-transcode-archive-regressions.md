# [M] Fix HLS, transcode, archive budget, mux, and hang regressions

## Goal

Fix the verified regressions, missed siblings, and budget edge cases introduced across `#15110`, `#15122`, `#15137`, `#15109`, `#15106`, and `#15099` in `moq-hls`, `moq-transcode`, `moq-archive`, `moq-net`, `moq-mux`, `moq-webrtc`, and `js/hang`, with deterministic tests failing without each fix:

1. **`moq-hls` finished live renditions (`#15110`):**
   - `rs/moq-hls/src/export/renditions.rs:198-205, 1102-1166`: stop `end_only(start, end)` from overriding `skip_windowed(..., existing=true)` so an open live rendition that finishes with an explicit `end` (`#15079`) is kept in place without warning, without clearing `.current(false)`, and without skipping audio autoselect or `refresh_text`.
   - `rs/moq-hls/src/export/renditions.rs:943`: filter windowed renditions in `wait()` as well so `wait()` does not hold subscriptions on renditions `sync()` ignores.
2. **`moq-transcode` low-bitrate ladder (`#15122`):**
   - `rs/moq-transcode/src/catalog.rs:536-565`: compute `Cap`'s `top` bitrate **per codec** instead of globally across all codecs so a higher-bitrate H.265 rung cannot scale down and drop a lower-bitrate H.264 rung that already undercuts the source.
   - `rs/moq-transcode/src/catalog.rs:146-152, 483-496` & `rs/moq-transcode/src/pipeline.rs:285`: keep `top` alongside `held` ceiling in hysteresis (avoiding spurious rung rescaling/renaming when source resolution drops while bitrate stays in `(held, 2*held]`), and handle equal-size non-progressive non-fallback rungs in `holds()` when `source.bitrate` drops below `rung.bitrate`.
3. **`moq-archive` shared memory budget & `poll_peek_frame` (`#15137`):**
   - `rs/moq-archive/src/producer/track.rs:724-725`: clear `*claim = None` before calling `share.claim(growth)` so replacing an admitted `Claim` never double-books or queues behind itself.
   - `rs/moq-archive/src/producer/track.rs:603-628`: suppress `prune_at()` and `Event::Skip` network I/O while `self.claim` is admitted (matching `refresh_at()`), avoiding pinning up to 32 MiB across unrelated I/O.
   - `rs/moq-archive/src/producer/resume.rs:126, 243`: race `shared.poll_finish` against `share.charge(...).await` so shutdown does not stall under budget saturation during resume.
   - `rs/moq-archive/src/producer/track.rs:849-885`: avoid queuing uncharged skip `Put`s on `try_grow` failure (account/defer cleanly under budget).
   - `rs/moq-archive/src/producer/budget/model.rs:64-68`: extend the `klaw` liveness model to two competing groups with `group_A + group_B > total` so cross-group `TOTAL` contention is verified.
   - `rs/moq-net/src/model/group/consumer.rs:226, 1209-1215`: prevent `poll_peek_frame_copy` from leaking `self.cursor.partial = true` during flight catch-up, and reset `single: false` on `group::Consumer::clone()` so clones that never peek retain normal prefetch batching.
4. **`moq-mux`, `moq-archive` split-group, `js/hang`, and `moq-webrtc` missed siblings (`#15109`, `#15106`, `#15099`):**
   - `rs/moq-mux/src/container/flv/import.rs:344-348, 943-959`: unwrap post-32-bit-wrap timestamps for non-coded FLV sequence headers before calling `self.reserve(timestamp)`.
   - `rs/moq-mux/src/container/ts/import.rs:3415-3447`: cap `span` at `MAX_SPAN` (1s) in `burst()` for complete PES (`pes_len == None`) as well as bounded PES.
   - `rs/moq-archive/src/producer/track.rs:958-960` & `rs/moq-archive/src/consumer/index.rs:344-354`: keep split-group heads in `self.newest` for `info_refresh` even when `dvr` is `None`, and back up the consumer LIST cursor to `(latest.0, 0)` (not just 1 object) so 3+-object split-group heads refresh their retention timestamps.
   - `js/hang/src/catalog/window.ts:32-35`: replace the `f64` multiplication in `contains()` with an exact comparison that preserves fractional `timestamp.value` (for example splitting `timestamp.value` into an integer `BigInt` part and a fractional remainder) so Unix-epoch 90 kHz timestamps do not lose precision relative to Rust `rs/hang/src/catalog/mod.rs:115-118` (`u128`) while keeping all fractional playhead tests in `js/hang/src/catalog/window.test.ts:11-16` (`1.5`, `2.1`, `1.75`) green.
   - `rs/moq-mux/src/container/mkv/import.rs:1765-1780`: read `coded_width`/`coded_height` from `av1C` `configOBUs` in `build_av1_config` (reusing `codec::av1::config_from_av1c`), matching MP4/FLV.
   - `rs/moq-webrtc/src/client/mod.rs:146-158`: reuse prebuilt `reqwest::Client` instances on `Client` instead of constructing a fresh client on every `DELETE` and bearer-authenticated `POST`.

Non-goals: removing `poll_peek_frame` (preserved through `cutover-rs.md`), Windows single-capture dead helpers from `#15141` (already owned by [moq-video-single-capture-cross-lint.md](/quest/0.22.0/moq-video-single-capture-cross-lint.md)), or NVIDIA hardware test flakes (owned by [nvidia-transcode-hardware-failures.md](/quest/0.22.0/test-flakes-15/nvidia-transcode-hardware-failures.md)).

## Plan

Decided 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ keep `poll_peek_frame` (carrying it into `rattle/moq_host` and `cutover-rs.md`) and fix `#15137`'s budget edges together with the `#15110`, `#15122`, `#15109`, `#15106`, and `#15099` media/mux regressions in one focused `0.22.0` quest (rejected: reverting `poll_peek_frame`; pushing minor sibling fixes to `0.23.x`).

### Steps

1. **`rs/moq-hls`:** Drop the redundant `end_only` override on existing renditions in `sync()` (`renditions.rs:1102, 1131, 1162`) so `skip_windowed` governs uniformly (matching `hls_window_filter_keeps_a_finished_rendition_in_place`), filter windowed renditions in `wait()`, and add an end-to-end `sync()` regression test for an open live rendition finishing with `end: Some(t)`.
2. **`rs/moq-transcode`:** Group `top` per codec in `catalog.rs:536-565`, carry `(top, ceiling)` (or equivalent) through hysteresis in `catalog.rs`/`pipeline.rs`, and tighten `holds()` for equal-size non-progressive rungs. Add multi-codec and resolution-drop unit tests in `catalog/cap_test.rs`.
3. **`rs/moq-archive` & `rs/moq-net`:** Fix `track.rs:724` claim replacement, suppress `prune_at()`/`Event::Skip` while `self.claim.is_some()`, race `poll_finish` in `resume.rs`, handle skip-record budget exhaustion cleanly, expand `budget/model.rs` to 2 competing groups (`klaw`), fix `poll_peek_frame_copy`'s `partial` leak and `Clone` resetting `single = false`, and fix split-group `newest` + `consumer/index.rs` re-list cursor.
4. **`rs/moq-mux`, `rs/moq-webrtc`, `js/hang`:** Fix FLV post-wrap sequence header unwrapping, TS `burst()` `MAX_SPAN` cap for complete PES, MKV `build_av1_config` `av1C` dimensions, `moq-webrtc` `Client` reuse, and exact integer+fraction `contains()` comparison in `js/hang` (keeping fractional `window.test.ts` cases green).
5. **Verification:** Run `just rs fast moq-hls`, `just rs fast moq-transcode`, `just rs fast moq-archive`, `just rs fast moq-mux`, `just rs fast moq-webrtc`, `just js fast hang`, and `just ci`.

Public API: none. Wire: none.

## Related

- [moq-dev/moq#15110](https://github.com/moq-dev/moq/pull/15110) - `moq-hls` presentation-window filtering
- [moq-dev/moq#15122](https://github.com/moq-dev/moq/pull/15122) - `moq-transcode` low-bitrate ladder capping
- [moq-dev/moq#15137](https://github.com/moq-dev/moq/pull/15137) - `moq-archive` shared memory budget and `poll_peek_frame`
- [moq-dev/moq#15109](https://github.com/moq-dev/moq/pull/15109) - TS Opus, archive split-group, FLV wrap, and hang parity fixes
- [moq-dev/moq#15106](https://github.com/moq-dev/moq/pull/15106) - AV1 `av1C` `configOBUs` dimensions
- [moq-dev/moq#15099](https://github.com/moq-dev/moq/pull/15099) - `moq-webrtc` HTTP signaling client bounds
- [Lint moq-video single-capture features across macOS, Windows, and iOS](/quest/0.22.0/moq-video-single-capture-cross-lint.md) - already owns the `#15141` Windows camera-only dead-helpers sibling
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - preserves `poll_peek_frame` via `rattle/moq_host`
