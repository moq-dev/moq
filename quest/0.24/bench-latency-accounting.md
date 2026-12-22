# [S] Separate catch-up join age and measure delta-frame latency in moq-bench

## Goal

`moq-bench` (`rs/moq-bench/src/connection.rs`) excludes pre-join catch-up groups from live delivery latency histograms (recording them separately if reported) and measures delta-frame latency alongside keyframe latency on `video-heavy` workloads.

Non-goals: changing `moq-net` wire protocols or public library APIs.

## Plan

Combines [moq-dev/moq#10328](https://github.com/moq-dev/moq/issues/10328) and [moq-dev/moq#10198](https://github.com/moq-dev/moq/issues/10198), both in `rs/moq-bench/src/connection.rs` (`read_group` / `drain`) and bench stats.

Steps:
- **Exclude catch-up groups from live delivery latency (`#10328`):** track when each viewer subscription establishes (handling publisher/subscriber clock alignment cleanly) so historical catch-up groups published before join do not contaminate live p99 latency during ramp/ceiling runs (optionally reporting catch-up/join latency separately).
- **Measure delta-frame latency (`#10198`):** encode a compact send timestamp in delta frames while preserving exact `frame_size` and cadence in `bench/workloads/video-heavy.toml`, report keyframe and delta-frame latency percentiles separately, and sweep across bufferbloated viewer shares (`AGENTS.md`).
- Add unit tests verifying pre-join catch-up groups are separated and delta-frame latency samples are recorded accurately.

Public API: none. Wire: none.

## Related

- [Relay fast-path spike](/quest/0.22.x/relay-fast-path-spike.md) - evaluates `video-heavy` delta-frame latency
- [Relay fast-path spike](/quest/0.22.x/relay-fast-path-spike.md) - evaluates `video-heavy` delta-frame latency

## Closes

- [#10328](https://github.com/moq-dev/moq/issues/10328)
- [#10198](https://github.com/moq-dev/moq/issues/10198)
