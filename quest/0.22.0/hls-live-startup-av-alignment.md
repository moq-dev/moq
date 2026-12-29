# [S] Align moq-hls live playlist startup A/V window and revert #14910 harness bypass

## Goal

Fix `moq-hls`'s live playlist startup A/V alignment when audio begins later than video on the broadcast grid (e.g., the `live raised` case from [#14887](https://github.com/moq-dev/moq/issues/14887) where audio starts 1.32 s after video, causing Chrome/hls.js to present `mediaTime = 0` and then jump to `1.37 s`) without pushing late-joining live viewers away from the live edge, and revert [#14910](https://github.com/moq-dev/moq/pull/14910)'s `allowInitialLiveStartupSkip` test-harness bypass in the same PR so `just test hls-player` (`player::long_gops`) passes strictly with no per-test jump exemptions.

Non-goals: weakening `#EXT-X-START` or jump assertions in `test/video/src/hls.ts`, redesigning `moq-hls`'s grid/playlist index (explored separately in [hls-unified-index-spike.md](/quest/0.23.x/hls-unified-index-spike.md)), or changing VOD/range playlist startup semantics.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Revert `#14910`'s `allowInitialLiveStartupSkip` harness exemption and fix the server-side live startup A/V alignment root cause together in one `0.22.0` quest so `hls-player` stays green without reintroducing the `10/14` flake in between (rejected: keeping `#14910` as-is; reverting `#14910` separately ahead of the server fix).

### Evidence

- Issue [#14887](https://github.com/moq-dev/moq/issues/14887): in `player::long_gops`, `live raised` opened video and audio segments on the same 3 s grid line while raised audio started 1.32 s after video (`buffered: [[1.322667, 3]]`). Without aligned initial A/V coverage, hls.js seeks to `1.372666 s` to skip the unbuffered gap, and Chrome intermittently presents frame `t = 0` first (`10/14` runs under `taskset -c 0-3`), triggering a `[0, 1.366667]` jump.
- PR [#14910](https://github.com/moq-dev/moq/pull/14910) added `allowInitialLiveStartupSkip` in `test/video/src/hls.ts:13-150` and enabled it solely for `live raised` (`test/video/long-gops.browser.ts:24`), papering over the live playlist's unaligned startup window instead of fixing the playlist.
- `rs/moq-hls/src/server/routes.rs:300-306` currently emits `#EXT-X-START` on master playlists for recorded ranges only (`start_info.and_then(|info| info.offset)`). Emitting a fixed `TIME-OFFSET` on a live master while segment 0 remains in the 16 s sliding window would drag a viewer joining 15 s later back ~14 s behind the live edge.

### Steps

1. **Fix live playlist startup alignment in `rs/moq-hls` without regressing late-join live latency:**
   - Inspect `rs/moq-hls/src/export/renditions.rs`, `rs/moq-hls/src/export/segments.rs`, and `rs/moq-hls/src/server/routes.rs:300-306`.
   - **Preferred approach:** Advance/align the initial live playlist window across audio and video renditions (or withhold an audio-less leading video segment until the first segment covered by both active audio and video, or trim/align the initial live start) so a live playlist never advertises leading video that no audio covers.
   - **Alternative only if window advancement is infeasible:** Emit `#EXT-X-START` in `routes.rs:300-306` **only** when the live playlist is still short enough that a player would begin inside that first segment anyway (never emitting a stale segment-0 offset once live playback has advanced past it, so late joiners stay at the live edge).
   - Ensure the fix preserves low-latency startup, classic and LL-HLS conformance (`just rs hls-conformance`), audio-only / video-only broadcasts, and existing `live even` / `live long` / `recorded` / `range` tests.
2. **Revert [#14910](https://github.com/moq-dev/moq/pull/14910) cleanly:**
   - Remove `allowInitialLiveStartupSkip` and `initialSeek` / `liveStartupSkip` from `test/video/src/hls.ts` and `test/video/long-gops.browser.ts`, restoring `#14861`'s strict jump invariant where only a declared `#EXT-X-START` seek is distinguished from playback jumps.
3. **Add unit, late-join, and browser verification:**
   - Add deterministic unit tests in `rs/moq-hls` covering:
     - A live broadcast whose first audio sample starts >1 s after video's first segment (no unaligned audio-less leading video at join).
     - A viewer joining **15 s into** that same broadcast while segment 0 is still inside the sliding window, verifying the viewer joins near the live edge (not pulled back to `t = 1.32 s`).
   - Reproduce the failure with `#14910` reverted and the server fix disabled under `taskset -c 0-3 just test hls-player` (`long_gops`), then verify repeated `taskset -c 0-3` runs of `player::long_gops` and the full `just test hls-player` + `just rs hls-conformance` + `just ci` pass with `#14910` removed.

Public API: none. Wire: none (HLS playlist output only).

## Related

- [#14887](https://github.com/moq-dev/moq/issues/14887) - original `live raised` startup jump report closed by `#14910`
- [#14910](https://github.com/moq-dev/moq/pull/14910) - harness bypass reverted by this quest
- [Spike: unified moq-lite-08 stateless timeline index for moq-hls](/quest/0.23.x/hls-unified-index-spike.md) - future `moq-hls` index unification

## Hosts

- linux - Chromium `just test hls-player` runs on Linux
