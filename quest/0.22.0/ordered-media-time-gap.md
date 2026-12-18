# [S] Return an Old gap when Rust ordered reads pass an owed group on media time

## Goal

A Rust `moq-net` ordered read returns an `Item::Gap` (`Old`) whenever media-time budget expiry passes an owed group, matching wall-clock expiry and `@moq/net`, with no public API or wire change.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12280](https://github.com/moq-dev/moq/issues/12280) (found during `quest/0.22.0/ordered-read-rereview-fixes.md`).

Repro (`rs/moq-net/src/model/track/test.rs`): on a received timed track with `max_age = 500ms`, write and deliver group 0, then write group 2 (100 ms) and group 3 (2000 ms) without group 1. Today Rust `Ordered` returns `["group 2", "group 3", "pending"]`, while wall-clock expiry (`a_gap_is_returned_once`) and `@moq/net` both return `["gap 1..2 (old)", "group 2", "group 3"]`.

Approach:
- Trace `Ordered::poll_item` (`rs/moq-net/src/model/track/ordered.rs`) and its drop drain (`find_gap(false)`): queue the `Old` gap verdict in the drop record whenever a media-time budget check passes an owed key, matching wall-clock expiry.
- Add the exact repro regression test in `rs/moq-net/src/model/track/test.rs` asserting `gap 1..2 (old)` precedes `group 2`, and cover waking an ordered read owed a media-time gap when a successor's first frame advances media time past the budget (strengthening any existing media-time wake test if PR #12267 has already landed).

Public API: none. Wire: none.

## Closes

- [#12280](https://github.com/moq-dev/moq/issues/12280)
