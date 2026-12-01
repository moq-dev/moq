# [S] Settle the 11-30 paired bench regressions

## Goal

Each of the five regressions that the 11-30 Nightly's `Rust shared bench targets` confirmed is fixed at its cause, or accepted in this epic's README with instruction counts and its culprit PR.

## Plan

Paired comparison of `64ff4bb1d` against `3be969a37` ([run 46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170), aarch64):

- `rust/shared/annexb-export-bytes/1tracks-64frames/4096` +10.5%
- `rust/shared/annexb-export-queued-groups/64/1` +11.4%
- `rust/shared/stats/prefix/10000p_2d_0h` +15.6%
- `rust/shared/stats/roots/10000p_1r` +13.8%
- `rust/shared/stats/tick/1000p_4t_10pct` +14.0%

Leads, not yet measured:

- `stats/*` (`rs/moq-stats/benches/producer_tick.rs`): [moq-dev/moq#10013](https://github.com/moq-dev/moq/pull/10013) is the only change in range to `rs/moq-stats` or moq-net's `stats.rs` besides [moq-dev/moq#9919](https://github.com/moq-dev/moq/pull/9919). It adds an `Announced` (two `Option<u64>`) to every path's `Usage`, merged on each tick.
- `annexb-export-*` (`rs/moq-mux/benches/containers.rs`): candidates are [moq-dev/moq#9923](https://github.com/moq-dev/moq/pull/9923), [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954), [moq-dev/moq#9967](https://github.com/moq-dev/moq/pull/9967), and [moq-dev/moq#10034](https://github.com/moq-dev/moq/pull/10034).

Use the method in this epic's README: count user instructions per iteration on one pinned core (`taskset`) at both ends and at each candidate, and weigh small steps against fat-LTO inlining moves. First read the next scheduled Nightly: a pair that swings back by about as much with no change between the commits is noise.
