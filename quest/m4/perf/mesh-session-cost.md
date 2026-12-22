# [M] Mesh session cost

## Goal

moq-net's per-session cost in the random-mesh tests drops, measured by a
benchmark swept over sessions and announces: announce handling,
`sync_route`/`requests_route`, `OriginScope::relative` rebuilding its
patterns on every call, and per-session setup (about 25%).

## Plan

Found by [moq-dev/moq#6987](https://github.com/moq-dev/moq/pull/6987)'s
profile of the moq-net mesh tests (8.4 s, barely changed there because the
cost is production code). Cache `OriginScope::relative`'s patterns first;
benchmark before changing the rest.

Public API: none expected.

The per-reader cost of a delivered group left this quest on 2026-12-22 for
[SPMC fanout](/quest/m4/relay-fast-path/spmc-fanout.md), whose
[spike](https://github.com/moq-dev/moq/pull/13172) skips most of it on the live edge.

Decided 2026-11-03 (maintainer, follow-up planning after the 2026-11-03 /quest-afk and /quest-complete runs): the route layer's floor-only batches belong here too. In
[moq-dev/moq#7676](https://github.com/moq-dev/moq/pull/7676)'s route layer,
any floor change sends a batch on each route stream, even when no announce
changed.
Measure that floor-only batch cost against session count, and batch or
coalesce floor changes if it grows with sessions, in this quest.

Moved to lab 2026-11-12 (maintainer, /quest-audit): an internal optimization with no public API or wire change.
