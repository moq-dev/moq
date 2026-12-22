# [S] Lock profiles find why switch records stop alternating

## Goal

`just bench-profile lock` (`bench/profile.py`) keeps refusing a capture
whose switch records stop alternating, and the cause of those records is
found and fixed, so 16-worker captures on a quiet host complete. Lost perf
records are reduced by a larger buffer for high-switch shapes, and the
number lost is reported beside the result. Lock profiles also classify
`parking_lot` (`kio::Lock`) contention waits accurately and see shared
`moq-tokio` worker threads when active.

## Plan

Decided 2026-11-03 (maintainer, /quest-plan of the follow-ups from
[moq-dev/moq#7742](https://github.com/moq-dev/moq/pull/7742)): in the perf
epic. The `bench-profile lock` bullet moved here from the former
`cluster-route-memory` quest, since it has nothing to do with route memory.

- Decision prompt (maintainer, 2026-11-03): cluster-route-memory said to
  tolerate and count nonalternating switch records, while #7742 said to keep
  refusing them:
  - ✅ Strict: keep refusing, find the root cause, and drop the
    tolerate-and-count bullet.
  - Tolerate and count.
- Occurrences:
  - #7742's second current-source capture at 16 workers was refused with
    `worker kuic-0 (1448077) has nonalternating switch records`. No
    other agent was running, so outside load is not an established cause.
  - [moq-dev/moq#7533](https://github.com/moq-dev/moq/pull/7533) could not
    record base chat at 16 workers.
  - The former `kio-channel-contention` notes, and the log lock profile quest
    #7742 deleted, also record refusals.
- Check: the refusal is at `bench/profile.py:131`, with its test at
  `bench/profile.test.py:459`. Duplicate records at one timestamp are
  already skipped; records at distinct timestamps still refuse. Capture the raw records of a refused run and
  see whether they come from perf losing records, from records out of order
  across CPUs, or from a parse error. Fix the cause in the capture or the
  parser.
- Lost records: [moq-dev/moq#7534](https://github.com/moq-dev/moq/pull/7534)
  raised the perf buffer by hand (`SPIKE_PERF_BUFFER`). Size the buffer for
  high-switch shapes, report the lost count, and cover both in
  `bench/profile.test.py`.
- Folded 2026-12-07 from deleted `route-lock.md`: make `bench/profile.py lock`
  also accept `tokio-rt-worker` threads (flagged in
  [moq-dev/moq#7493](https://github.com/moq-dev/moq/pull/7493)).
- Folded 2026-12-22 (maintainer, `/quest-import` of
  [moq-dev/moq#12960](https://github.com/moq-dev/moq/issues/12960); the two bug
  fixes in `#12960` are handled in a separate fix PR, and its `session::Stats` /
  `stats::Session` rename and TS-segment HLS import ideas were dropped):
  - **Lock profiler misses `parking_lot`**: `kio::Lock` switched to
    `parking_lot::Mutex` (`rs/kio/src/lock.rs:8`), while
    `bench/profile.py:18,21-23` still matches only `std`'s
    `Mutex::lock_contended` (`MUTEX`) and `std`/glibc futex frames (`BLOCKED`,
    plus the `scope` description at `:177`). Update `BLOCKED`, `MUTEX`, `scope`,
    and `bench/profile.test.py` so `parking_lot` (`kio::Lock`) waits are
    classified as mutex waits instead of `other`/`futex`.
  - **Profiler misses shared `moq-tokio` runtime threads**:
    `rs/moq-tokio/src/runtime.rs:104` names fallback Tokio runtime threads
    `moq-tokio` (without a `-<N>` suffix), which `WORKER` at
    `bench/profile.py:18` does not match. Match `moq-tokio` workers (or give
    them indexed names) when active and cover in `bench/profile.test.py`. Note:
    this matters less on Linux once
    [moq-dev/moq#12880](https://github.com/moq-dev/moq/pull/12880) makes `kuic-N`
    workers default, so check whether `moq-tokio` workers still show up in
    shared/fallback captures when implementing.

Public API: none. Wire: none.

## Related

- [#12960](https://github.com/moq-dev/moq/issues/12960) - profiler leftovers folded here; the issue's two bug fixes are owned by a separate fix PR
