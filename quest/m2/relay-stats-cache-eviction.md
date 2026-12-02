# [M] Fix --stats-enabled breaking --cache-capacity eviction under subscriber rejoins

## Goal

A `moq-relay` running with both `--cache-capacity` and `--stats-enabled` keeps cached group memory bounded under its configured capacity even when subscribers rejoin frequently, instead of skipping eviction and growing at the track's full ingest rate.

Non-goals: tenant-level cache fair share across multiple competing publishers (tracked in [cache-fairness](/quest/m4/cache-fairness.md)).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10330](https://github.com/moq-dev/moq/issues/10330)): ✅ place in `m2` so the `0.22.0` cut does not ship a production OOM under `--stats-enabled --cache-capacity`, without blocking unrelated `release` backports (rejected: `m0`; leaving open until reproduced on `main`).

Reported symptoms ([moq-dev/moq#10330](https://github.com/moq-dev/moq/issues/10330), external report on `0.17.10` and `0.17.18`):
- With one publisher at ~1.9 Mbit/s, `--cache-capacity 16MiB --stats-enabled`, and one subscriber rejoining every 6 s, relay memory grows at ~10 MiB/min (full ingest rate, 162 MiB after 15 min) because `TrackState::pay_debt` skips nearly every group as recently used (`slot.cache_accessed() > average`).
- Disabling stats session tagging (`Handle::session` returning `Session::default()`) stops the growth; with stats off, memory stays flat near the cap.

Investigation and fix steps:
- Reproduce first on `main` (unit or integration test on the paused clock with a bounded `cache::Pool`, `--stats-enabled` / tagged `stats::Session`, one publisher, and a subscriber rejoining every 6 s). Check both frame memory and group-shell / metadata accumulation.
- Identify the exact mechanism: on `main`, `TrackState::pay_debt` (`rs/moq-net/src/model/track.rs:4458`) still rotates groups with `slot.cache_accessed() > average` (protection check at `:4501`) behind `EVICT_SCAN = 4`, and although `main` added `fresh` frame-shedding (`track.rs:4546-4562`), shed group shells remain in `self.evict` and `moq-stats` shares the same `cache::Pool` (so low-byte stats tracks or session-tagged accesses can depress `pool.average()` or leave empty shells saturating `EVICT_SCAN`).
- Fix the root cause cleanly rather than papering over it (for example: isolate or prevent stats/session tagging from poisoning media eviction ordering, ensure already-shed shells cannot starve `pay_debt` under `EVICT_SCAN`, and ensure a track over capacity always makes eviction progress).
- Add a deterministic regression test proving bounded pool usage and heap retention under `--stats-enabled` + frequent subscriber rejoins, and note in PR `## Follow-ups` whether `release` (`0.17.x`) needs a backport if it is still active before `0.22.0` cuts.

Public API: none expected. Wire: none.

## Closes

- [#10330](https://github.com/moq-dev/moq/issues/10330)

## Related

- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - broader cross-tenant eviction policy after `0.22.0`
