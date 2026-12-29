# [S] Fix stats::report benchmark after Registry cardinality cap and clean stale MIGRATE.md entries

## Goal

Restore the red `Instructions` workflow on `main` ([#14946](https://github.com/moq-dev/moq/issues/14946)) by updating `rs/moq-net/benches/stats.rs` to account for [#14789](https://github.com/moq-dev/moq/pull/14789)'s 256-entry `max_entries_per_prefix` rollup default, and remove the stale `stats.roots` / `MOQ_STATS_ROOTS` mentions left in `rs/moq-relay/MIGRATE.md`.

Non-goals: changing the production default `max_entries_per_prefix = 256` or modifying `Registry` rollup semantics.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Fix `#14946` and clean up `#14789`'s stale `rs/moq-relay/MIGRATE.md` entries in the same PR. Filed in `quest/0.22.0/` because `Instructions` is a signal-only suite (`quest/0.24/release-checks.md`, 2026-12-26 decision) and does not block `0.22` release cuts.

### Evidence

- Instructions CI run [52555249495](https://github.com/moq-dev/moq/actions/runs/52555249495) ([#14946](https://github.com/moq-dev/moq/issues/14946)) panicked at `rs/moq-net/benches/stats.rs:106:9`:
  - `stats::report[1000x10]`: `assertion left == right failed: one entry per broadcast and tier: left: 2570, right: 10000`
  - `stats::report[1000x1]`: `assertion left == right failed: one entry per broadcast and tier: left: 257, right: 1000`
  - Cause: `#14789` introduced `stats::Config::max_entries_per_prefix` (default `256`), so 1,000 flat sibling broadcasts roll up to `256 + 1 = 257` entries per tier while the benchmark still constructs a default `Registry` and asserts `report.traffic.len() == broadcasts * tiers`.
- `rs/moq-relay/MIGRATE.md:55` and `rs/moq-relay/MIGRATE.md:64` still list `MOQ_STATS_ROOTS` and `stats.roots` in the unpublished `0.22 -> 0.23` section even though `#14789` deleted both options.

### Steps

1. **Fix `rs/moq-net/benches/stats.rs`:**
   - Configure the `stats::report` benchmark `Registry` with `stats::Config::default().with_max_entries_per_prefix(broadcasts)` (or `usize::MAX` / explicit unrolled cap) so the existing `1000x1` and `1000x10` cases still measure reporting 1,000 distinct broadcast entries per tier without changing their existing instruction-tracking baseline keys, and assert the expected `broadcasts * tiers` count cleanly.
   - Optionally add a small capped-rollup case if useful without slowing `just bench-profile instructions`.
2. **Clean stale `0.22 -> 0.23` migration notes in `rs/moq-relay/MIGRATE.md`:**
   - Remove `MOQ_STATS_ROOTS` (line 55) and `stats.roots` (line 64) from the unpublished `0.22 -> 0.23` section and ensure `#14789`'s removal of `stats.roots` and addition of `stats.max_entries_per_prefix` are accurately reflected (do not edit published sections owned by `sh/migrate.sh`).
3. **Verify:**
   - Run `cargo bench --locked -p moq-net --bench stats -- --test` (or `just bench-profile instructions` / `swole` on `rs/moq-net/benches/stats.rs`), `sh sh/migrate.sh`, `just check`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14946](https://github.com/moq-dev/moq/issues/14946)

## Related

- [Fold retag_with_publisher into Session::retag in 0.23](/quest/0.23/stats-fold-retag-publisher.md) - sibling `moq-net::stats` cleanup from the 24h audit
