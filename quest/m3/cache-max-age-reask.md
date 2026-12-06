# [S] Re-ask upstream for cached groups past finite max age without GROUP_END or successor

## Goal

Ensure a relay never answers a bounded request (`fetch_group` or bounded `SUBSCRIBE`) from cache under a finite `max_age` unless it can prove upstream would still serve the group (via `GROUP_END` or a known successor), asking upstream again otherwise.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10628](https://github.com/moq-dev/moq/issues/10628)): ✅ under a finite `max_age`, ask upstream again for a cached group that has neither a `GROUP_END` nor a known successor, upholding the `AGENTS.md` cache-transparency invariant (rejected: bounding the cache hit by local wall clock since arrival).

- Culprit context: `fetch_group` had this gap and [moq-dev/moq#10607](https://github.com/moq-dev/moq/pull/10607) shared that judging (`TrackState::aged_past` in `rs/moq-net/src/model/track.rs`) with bounded `SUBSCRIBE` ranges.
- Update `TrackState` / relay cache lookup so finite-`max_age` bounded requests without `GROUP_END` or a successor query upstream before serving the cached copy.
- Add regression tests covering both `fetch_group` and bounded `SUBSCRIBE` ranges where the publisher moves past `max_age` while the relay holds only group 0.

## Closes

- [#10628](https://github.com/moq-dev/moq/issues/10628)
