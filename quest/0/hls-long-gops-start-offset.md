# [S] Fix moq-hls long_gops EXT-X-START offset on Linux arm64

## Goal

Identify why `player::long_gops`'s `/long/master.m3u8?start=6` `#EXT-X-START` offset differs by one 48 kHz AAC frame (`1.37333` vs hardcoded `1.39467`, delta `0.02134 s` ≈ `1024/48000`) on Linux `aarch64` with FFmpeg 9.0.2, fix any `moq-hls` or `moq-mux` timestamp calculation bug if present, and tie the test's exact `#EXT-X-START` assertion to the generated fixture's actual audio/video timestamps rather than a single-platform hardcoded decimal so `just test hls-player` passes reliably across platforms and FFmpeg versions.

Non-goals: loosening the assertion into a tolerance band, weakening `#14525`'s browser range-jump check, or changing HLS playlist format, public API, or wire behavior.

## Plan

Placed in `quest/0/` per [quest/README.md](/quest/README.md): Nightly run [52346473162](https://github.com/moq-dev/moq/actions/runs/52346473162) (`#14825`) failed `tests / Tests (js)` specifically on `just test hls-player` (`player::long_gops`), which is a release-gate suite ([release-checks.md](/quest/0.24/release-checks.md#L30)).

### Evidence

- `rs/moq-hls/tests/integration/player.rs:506-512` asserts `assert_eq!(offsets, ["1.39467,PRECISE=YES"], "{range_master}")`, hardcoded by `#14525` (`658000e423`) before the `flake.lock` bump in `#14706` (`ef5e7e9db8`) updated the dev shell to FFmpeg 9.0.2.
- On Linux `aarch64` in the default dev shell with FFmpeg 9.0.2, `/long/master.m3u8?start=6` returns `#EXT-X-START:TIME-OFFSET=1.37333,PRECISE=YES`, failing `player::long_gops` before Chromium launches.
- `rs/moq-hls/src/export/rendition/vod.rs:180-189` (`start_offset`) computes `offset = media.saturating_sub(first)` from each rendition's first segment start, first media sample, and segment length, and `rs/moq-hls/src/server/routes.rs:300-307` emits `#EXT-X-START:TIME-OFFSET={:.5},PRECISE=YES`.

### Steps

1. Inspect the generated `/long` transport stream's actual audio and video sample timestamps (PTS/DTS and first segment start) under FFmpeg 9.0.2 on Linux `aarch64` and compare them against `start_offset` (`rs/moq-hls/src/export/rendition/vod.rs:180-189`) and `moq-mux` demuxing to determine whether FFmpeg 9.0.2 shifts AAC priming/timestamps by one 1024-sample frame or whether `moq-hls`/`moq-mux` miscalculates a timestamp.
2. If a `moq-hls` or `moq-mux` timestamp calculation bug is found, fix the root cause and add a unit test pinning it.
3. Replace the hardcoded `"1.39467,PRECISE=YES"` check at `rs/moq-hls/tests/integration/player.rs:506-512` with an exact `#EXT-X-START:TIME-OFFSET=...,PRECISE=YES` expectation computed from the generated fixture's actual audio/video timestamps (no tolerance band), keeping the full browser `long-gops` range-jump check intact.

### Verification

- Run `just test hls-player` on Linux `aarch64` with FFmpeg 9.0.2 and verify `player::long_gops` passes through the browser check.
- Run `just rs fast moq-hls` and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14781](https://github.com/moq-dev/moq/issues/14781)

## Related

- [Fix Nightly cache_oracle warm-relay breaches on main](/quest/0/nightly-cache-oracle-warm-relay.md) - sibling release-blocker from Nightly run 52346473162
- [#14825](https://github.com/moq-dev/moq/issues/14825) - Nightly alert whose `Tests (js)` leg failed solely on `player::long_gops`
