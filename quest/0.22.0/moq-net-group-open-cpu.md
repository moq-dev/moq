# [M] Cut per-group opening CPU overhead in moq-net 0.22

## Goal

Reproduce the user-reported single-hop per-group opening CPU regression (~100 us/group in `0.22`) in a `moq-net` swole benchmark (timed and untimed, 1-group-per-frame vs open group) and eliminate the verified redundant track locks, drop-probe passes, and `BTreeMap`/`rangemap` skip-accounting overhead across `Producer::append_group`, `TrackState::commit_group`, `Subscriber::poll_recv_group`, and `TrackRun::poll_track` without weakening `lite-07` invariants.

Non-goals: building the lock-free SPMC relay fanout ring (`/quest/m4/relay-fast-path/spmc-fanout.md`) or changing the public `moq-net` API or wire protocol.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)): ✅ prioritize this user-reported 3-5x `0.22` single-hop per-group regression in `0.22.0` ahead of parked `m3`/`m4` perf quests (rejected: `0.22.x`; deferring to parked `record-run-map` / `relay-track-lock` / `audit-perf`).

1. **Benchmark first**: Add a `moq-net` swole benchmark covering single-hop 1-group-per-frame publishing and subscribing (timed and untimed, single subscriber and fanout) and capture a flamegraph / instruction breakdown on `HEAD` to verify the ~100 us/group profile before editing.
2. **Eliminate redundant track locks in `Producer::append_group` (`rs/moq-net/src/model/track/producer.rs:27-37,366,524-581`)**: Avoid re-locking `TrackState` in `first_frame` just to read `info.rescale` (already on `Producer.info`) and coalesce `append_key` + frame-0 `open_with`/`reveal`/`share_bound` lock acquisitions where possible.
3. **Cut per-group skip-accounting allocations in `TrackState::commit_group` / `insert_group` / `appended` (`rs/moq-net/src/model/track/state.rs:808-888,2913-3081`)**: Fast-path common sequential/contiguous group appends and avoid temporary `RangeSet`/`Vec` allocations in `skip_groups`/`change_drops` and redundant `production.produced` insert-then-remove churn on every timed group.
4. **Cut per-group drop-probe & `Record::reported` overhead (`rs/moq-net/src/lite/publisher.rs:5378-5600`, `rs/moq-net/src/model/resume/reader.rs:1606-1655`, `rs/moq-net/src/model/track/subscriber.rs:393-437`, `rs/moq-net/src/model/record.rs:36,85-97`)**: Skip no-op `poll_forward_drop` / `collect_drops` passes when no drops changed, and if `rangemap::RangeMap` in `Record::reported` still dominates the profile, fold the in-place run-map optimization from [record-run-map](/quest/m4/record-run-map.md) (updating or retiring it if fully absorbed).
5. **Verify**: Report before/after CPU-time and instruction counts from the swole benchmark in `## Validation`, run the full `moq-net` test/proptest/resume-model suite, and ensure `just api-diff --deny rust` is clean.

Public API: none. Wire: none.

## Closes

- [#11202](https://github.com/moq-dev/moq/issues/11202)

## Related

- [Record run map](/quest/m4/record-run-map.md) - overlaps `Record::reported` `rangemap::RangeMap` cost
- [Relay track lock](/quest/m3/relay-track-lock.md) - overlaps multi-worker `TrackRun::poll_track` lock contention
- [Perf audit](/quest/m3/audit-perf.md) - notes `track_stamp_groups/append` double lock and resume reader cost
- [SPMC fanout](/quest/m4/relay-fast-path/spmc-fanout.md) - separate relay-only lock-free live fanout ring
