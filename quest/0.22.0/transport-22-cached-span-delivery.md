# [S] Deliver cached two-group spans whole on moq-transport-22

## Goal

A bounded range over cached groups delivers every group whole on `moq-transport-22`, with a `moq-net` regression test for a two-group span and one viewer (unblocking the weekly `rust-session` and `rust-relay` session benchmarks).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12983](https://github.com/moq-dev/moq/issues/12983)):
- ✅ Fix `moq-transport-22` bounded-span delivery over cached groups so every group in the span arrives whole, and add a `moq-net` regression test for a two-group span and one viewer.

Culprit PR: [moq-dev/moq#12725](https://github.com/moq-dev/moq/pull/12725) (merge commit `b304fbb356`).

Verified evidence on `main`:
- Reproduces deterministically in `session_delivery_fetch_span[moq-transport-22/publishers=1/viewers=1/burst=2/span]` (and `publishers=16/viewers=1/burst=2/span`) with `assertion left == right failed: left: 256, right: 512` at `rs/moq-net/benches/session/mod.rs:1037`. All `moq-lite-07` span rows and `moq-transport-22` `1/1/burst=16` and 16-viewer rows pass before it; the panic aborts the rest of the benchmark target, stopping the weekly `rust-session` and `rust-relay` legs.
- Suspect: `rs/moq-net/src/ietf/subscriber.rs:4737` ([moq-dev/moq#12725](https://github.com/moq-dev/moq/pull/12725) changed live joins where `plan.start != Some(0)` from `track.start_resolved(largest.group)` to `track.start_at(largest.group)`). In `rs/moq-net/src/model/track/miss.rs:1609`, `Misses::judge` treats `!matches!(state.data.upstream.start, super::FeedStart::Resolved(_))` differently when deciding whether older groups below `start` are left `unasked`.

Guidance:
1. Reproduce with `nix develop --command cargo bench --locked -p moq-net --features moq-net/_fuzz --bench session` (filtering `fetch_span`) and trace why `burst=16` and 16-viewer rows pass while single-viewer `burst=2` delivers only one of the two 256-byte groups.
2. Fix the root cause across `rs/moq-net/src/ietf/subscriber.rs` and/or `rs/moq-net/src/model/track/miss.rs` without regressing #12725's range-FETCH routing behavior.
3. Add a deterministic `moq-net` regression test for a bounded two-group span over cached groups with one viewer on `moq-transport-22` (verifying it fails before the fix and passes after).
4. Verify with `just test rs`, the `session` bench `fetch_span` rows, `just test interop --all` (if wire-visible behavior changes), and `just ci`.

Public API: none. Wire: none.

## Closes

- [#12983](https://github.com/moq-dev/moq/issues/12983)

## Related

- [Sweep fan-out benchmarks over publishers and viewers and add HLS fan-out](/quest/0.22.x/bench-coverage/fanout-sweeps.md) - open PR [moq-dev/moq#12879](https://github.com/moq-dev/moq/pull/12879) also edits `rs/moq-net/benches/session/mod.rs`
- [Assert reader key-set agreement after Misses::chase](/quest/0.22.0/reader-key-set-invariant.md) - also touches `rs/moq-net/src/model/track/miss.rs`
