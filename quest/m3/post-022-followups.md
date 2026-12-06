# [S] Finish concrete 0.22.0 post-cut review leftovers

## Goal

Finish the concrete review leftovers dropped from the `0.22.0` cut once
[the release cut](/quest/m3/release/cut.md) lands: add the missing `moq-video`
and `moq-mux` CHANGELOG entries, confirm Nightly passes after
[moq-dev/moq#10545](https://github.com/moq-dev/moq/pull/10545), and settle the
two agent-declined API findings with the maintainer.

Non-goals: re-gating `0.22.0`, running full post-hoc API/Cargo/feature delta
re-audits on already-shipped `0.22.0` commits (the next API/wire cut re-creates
those three reviews), or duplicating the performance recheck (folded into
[audit-perf](/quest/m3/audit-perf.md)).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10768](https://github.com/moq-dev/moq/issues/10768)): ✅ fold
`#10768`'s performance-recheck items into
[audit-perf](/quest/m3/audit-perf.md) (which already requires `cut.md` and runs
the release baseline) and track only the concrete post-cut leftovers here,
skipping full post-hoc API/Cargo/feature delta re-audits (rejected: keeping the
full post-m2 API/Cargo/feature delta re-audits in an `[L]` quest; creating
separate standalone quests for perf recheck and all three reviews). Placed at
`quest/m3/post-022-followups.md` (outside `quest/m3/release/`) so it never
gates the `0.22.0` cut.

Checklist (after `cut.md` merges):

- Add missing `moq-video` CHANGELOG entries for
  [moq-dev/moq#10168](https://github.com/moq-dev/moq/pull/10168),
  [moq-dev/moq#10565](https://github.com/moq-dev/moq/pull/10565), and
  [moq-dev/moq#10566](https://github.com/moq-dev/moq/pull/10566) (WGC and Media
  Foundation behavior changes since 0.1.9).
- Add the missing TS-import `ts/video_timing.rs` rewrite note to `moq-mux`'s
  CHANGELOG entry for
  [moq-dev/moq#10499](https://github.com/moq-dev/moq/pull/10499) (which
  currently lists only the kodecs bump).
- Confirm Nightly passes after
  [moq-dev/moq#10545](https://github.com/moq-dev/moq/pull/10545)'s
  receive-window change (scheduled run
  [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240) failed
  bench, OBS, quic-interop, and fuzz jobs not yet checked against `#10545`).
- Confirm with the maintainer two findings an agent declined during the API
  shape review (and file follow-ups if either is accepted as a breaking change
  for the next cycle): `#[non_exhaustive]` on `moq_tokio::connection::Phase`,
  and libmoq's `moq_origin_create_with` (a `foo_with_x` name in a crate
  retiring after `0.22.0`).

Public API: none (unless the maintainer accepts one of the two declined API
findings as a follow-up). Wire: none.

## Required

- [Cut and publish the prepared breaking release](/quest/m3/release/cut.md) - `0.22.0` ships before these post-cut follow-ups run

## Closes

- [#10768](https://github.com/moq-dev/moq/issues/10768)

## Related

- [Performance audit](/quest/m3/audit-perf.md) - owns the `0.22.0` performance recheck items folded in from `#10768`
