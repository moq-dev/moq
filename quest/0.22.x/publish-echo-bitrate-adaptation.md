# [L] Adapt publisher encoder bitrate from viewer .echo reports in Rust and @moq/publish

## Goal

Publishers in Rust (`moq import --echo-path` and library encoder options) and `@moq/publish` consume viewer `.echo` feedback tracks and compose a viewer-derived bandwidth cap with the uplink `Allocator` for 1:1 calls through relays, guarded by a single-viewer / floor fan-out policy so one slow viewer never degrades multi-viewer broadcasts, verified on receiver-leg `moq-shaper` bufferbloat rows.

Non-goals: changing wire formats or adding relay-side congestion policy (feedback travels strictly through existing `.echo` tracks), or replacing simulcast ladders (`--rendition`) for large fan-out.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [#12422](https://github.com/moq-dev/moq/issues/12422)):
- ✅ Plan publisher-side `.echo` bitrate adaptation in Rust and `@moq/publish` with a single-viewer / floor fan-out protection guard (rejected: Close, Rust-only without `@moq/publish`).

Context: publishers already solicit viewer feedback (`hang::catalog::Echo`, `moq import --echo-path`, `@moq/publish` `echoPath` / `echo-path`), and viewers publish `hang::echo::Snapshot` (`feedback.json`) carrying connection `Transport` (`rate`, `rtt`, loss) and per-rendition `stalls`, `late`, and `underruns`. Today encoders follow only the publisher's uplink estimate (`moq_net::bandwidth::Allocator`), so receiver-side bottlenecks behind a relay cause video to back up instead of adapting encoder bitrate.

Steps:
- **Rust publisher-side `.echo` consumer and composable allocator**:
  - Discover and subscribe to viewer `.echo` broadcasts under the catalog's resolved echo prefix (`hang::echo::SUFFIX`, `hang::echo::TRACK`), reading `hang::echo::Snapshot` updates and bounding per-viewer tracking.
  - Convert viewer reports (`transport.rate`, `rtt`, loss, and rendition stalls/late/underruns) into a viewer-derived bandwidth estimate with an aggregation policy that follows the single viewer in 1:1 calls and protects fan-out broadcasts via a floor / multi-viewer guard so one constrained viewer cannot pull the encoder below the floor (or disengage adaptation once fan-out exceeds the threshold).
  - Compose the viewer-derived cap with the uplink `moq_net::bandwidth::Allocator` so `moq-video` and `moq-audio` encoders follow `min(uplink share, viewer-derived cap)` without breaking existing `Allocator` callers.
  - Wire it automatically in `moq import` (`rs/moq-cli`) whenever `--echo-path` is set, and expose the additive library option cleanly for Rust callers (aligning with `moq-video`/`moq-audio` `Options` and future `moq-publish`).
- **JS `@moq/publish` parity**:
  - Mirror the `.echo` feedback consumer, fan-out guard policy, and composable `Moq.Bandwidth.Allocator` cap in `js/publish` (`Broadcast` / `echoPath` / `<moq-publish echo-path>`), feeding the video and audio encoders with the composed allocator.
- **Verification**:
  - Unit tests in Rust (`moq-cli` / encoder crates) and JS (`js/publish`) covering single-viewer step-down/recovery, stale/departed viewer expiry, and fan-out floor protection under mocked clocks.
  - Receiver-leg `moq-shaper` bufferbloat (`rate` + `queue`, not random loss) rows for `publish -> relay -> play --echo`:
    - 1:1 row: encoder bitrate drops within a few seconds of receiver-leg congestion, video latency stays bounded with no audio loss, and bitrate recovers once congestion lifts.
    - 2-viewer row: one constrained viewer does not pull the encoder below the fan-out floor.
  - Verify `just api-diff --deny rust` and `just api-diff --deny js` (additive only).

Public API: additive publisher-side `.echo` bandwidth adaptation handle/options in Rust and `@moq/publish`. Wire: none.

## Closes

- [#12422](https://github.com/moq-dev/moq/issues/12422)

## Related

- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.24/mobile-sdk/publish-crate.md) - reusable Rust publisher crate that will carry the same echo-adaptation wiring
- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - sibling receiver-side ABR rendition selection for multi-rung ladders (owns [#12421](https://github.com/moq-dev/moq/issues/12421))
