# [S] Speed up moq-srt semantic_export_follows_a_slow_publisher_clock

## Goal

`server::test::semantic_export_follows_a_slow_publisher_clock` in `rs/moq-srt/src/server/test.rs` runs within the ~9 s bound `.config/nextest.toml` names as the slowest honest test (including on macOS debug builds), and still fails when the export stops following a slow publisher clock.

Non-goals: raising `.config/nextest.toml`'s timeout; silently moving the test to nightly and weakening the merge gate without maintainer approval; changing public APIs or wire behavior.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13510](https://github.com/moq-dev/moq/issues/13510). Follows up on [moq-dev/moq#12871](https://github.com/moq-dev/moq/issues/12871) and [moq-dev/moq#13003](https://github.com/moq-dev/moq/pull/13003) (which cut runtime ~4x without measuring macOS).

### Code context

- `rs/moq-srt/src/server/test.rs:555-622`: `semantic_export_follows_a_slow_publisher_clock` calls `slow_export_lag(Duration::from_secs(40 * 60))` under `#[tokio::test(start_paused = true)]`, publishing 2,400 one-second frames at 25 ppm slow through `origin::Producer`, `moq_net::clock::run`, `crate::ts::Subscriber`, `moq_mux::Pacer`, and `Egress`.
- On macOS debug builds this takes ~13.6 s alone and hits nextest's 60 s kill limit under load.
- Skew has little headroom: `slow_export_lag` runs at 25 ppm against the export release clock's 30 ppm maximum follow rate. Meanwhile `slow_clock_lag(25, 12)` (`rs/moq-srt/src/server/test.rs:469-488`) already exercises 12 hours of `Egress` stamping logic directly.

### Approach

1. **Profile first**: profile `semantic_export_follows_a_slow_publisher_clock` (on Linux and, where available, macOS) to break down where the 2,400 frames spend CPU across `origin`/`moq-net`, `moq_mux` jitter/pacing, `ts::Subscriber`, `Egress`, and paused-clock task scheduling.
2. **Optimize the measured bottleneck**: cut CPU cost in the test or export path so the test clears the ~9 s bound with headroom on macOS while still exercising the real semantic export following a slow publisher clock.
3. **Verify sensitivity and timing**:
   - Confirm the test fails when `Egress` stops following the clock (fixed anchor exceeds the bound).
   - Report before/after timings on debug builds (and macOS if available).
4. **Escalation fallback only if needed**: if profiling shows no way to keep the long semantic export inside ~9 s on macOS without dropping its signal, stop and ask the maintainer in PR `## Waiting` before moving the long export case to nightly (leaving `slow_clock_lag(25, 12)` in the default suite).

Public API: none. Wire: none.

## Closes

- [#13510](https://github.com/moq-dev/moq/issues/13510)

## Related

- [Gateway and GStreamer tests stop waiting on real time](/quest/0.24/strict-tests/media.md) - strict Vango `moq-srt` test rewrite
