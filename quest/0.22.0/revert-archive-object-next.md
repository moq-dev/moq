# [XS] Revert moq_archive::Info::object_next

## Goal

The unpublished raw-bytes helper `moq_archive::Info::object_next` introduced in [moq-dev/moq#12306](https://github.com/moq-dev/moq/pull/12306) is reverted, leaving structured end-of-recording summaries for `Producer::run() -> Result<Summary>` in `0.23`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ revert `#12306` (`Info::object_next`) rather than freezing a raw object-byte inspection workaround in `0.22.x` with zero callers in `moq` or `moq.pro` `main` (rejected: keeping `Info::object_next` on `main`).

Steps:
- Revert `#12306` in `rs/moq-archive/src/info.rs` (and any re-export/tests/CHANGELOG entry).
- Verify `just api-diff --deny --changed=origin/release rust` passes cleanly.

Public API: removes unpublished `moq_archive::Info::object_next`. Wire: none.

## Related

- [Return recording summary from archive Producer::run](/quest/0.23/archive-producer-summary.md) - clean `0.23` replacement for inspecting recorded track tails
