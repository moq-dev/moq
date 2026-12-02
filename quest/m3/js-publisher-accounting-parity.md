# [M] Make @moq/net direct and relayed reads report the same gaps as Rust

## Goal

`@moq/net` readers learn the same groups and gaps whether they read a publisher directly, through a cold relay copy, or through a warmed one, as the Rust `moq-net` harness proves for Rust. Every entry in the `known` list of `js/net/src/publisher_accounting.test.ts` is gone, each case reading what its Rust twin in `rs/moq-net/tests/integration/publisher_accounting.rs` reads.

Non-goals: Rust changes, except where a JS fix shows Rust diverges too.

## Plan

Split from [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md): the lite-07 wire-invariant proofs are Rust-only, so these JS gaps block nothing before the `0.22.0` cut.

The divergences the JS harness pins today:

- A read through the origin's own front (`origin.consume().request`) omits a gap a fill named not found over keys the publisher never produced: those below its first group once the handle closes, and every one a handler answered (`dropping`, `refusing`, and `unanswering handler`). `producer.subscribe` and relayed reads report them.
- The JS publisher keeps no record of the groups its cache let go of (Rust keeps `TrackState::departed`), so neither a direct read nor a cold relay copy names evicted groups (`evicted`, `time in evicted`).
- A relay copy, warm or cold, still waits on evicted groups once its readers parked, and names them not found only after the finish (`evicted`). A warmed copy asks a fill below its live group from 0, which the publisher drops whole (`time in evicted`, which reads `gap 0..4000 not found`).

Once JS records departures, mirror the Rust time-start fix: a lite-07 publisher answers a time start reaching back past every group it holds at the first key it names from that time (`SourceStart::Named` in `rs/moq-net/src/model/track.rs`, used by both `TrackRun::starts` and `TrackRun::report_started`), not at the next group held.

## Related

- [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) - the Rust harness and fixes these mirror
