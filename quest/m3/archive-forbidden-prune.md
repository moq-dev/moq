# [S] The archive reader confirms a prune when a missing object reads as forbidden

## Goal

`moq-archive`'s reader, on a store that refuses a GET of a missing key (a
prefix-scoped B2 key returns 403, `rs/moq-archive/src/mock.rs`'s
`deny_missing`), treats a pruned object as pruned: a time lookup falls back to
the history still kept, and an exact-group fetch drops the stale index entry,
instead of refusing as Internal. No public API change.

## Plan

Found by the retroactive Codex review of
[moq-dev/moq#9918](https://github.com/moq-dev/moq/pull/9918), which made writes
work on such stores, verified against main at `a62650a98f`. The reader still
reconciles only `Error::NotFound`: in a time lookup, `load` turns any other
error into `Search::Failed` (`rs/moq-archive/src/consumer/track.rs:352-361`),
refused as Internal (`track.rs:297-299`); in an exact-group fetch,
`serve_group` refuses as Internal and keeps the stale entry
(`track.rs:411-422`), so every later reader fails too. This hits DVR pruning on
a prefix-scoped B2 key.

Fix without matching on error kinds: after any object read failure, LIST and
drop the index entry only when the listing lacks the key, reporting which case
happened; otherwise keep the entry and return the original error. Today's
`index::pruned` (`rs/moq-archive/src/consumer/index.rs:191-205`) removes the
entry before it lists and never adds it back, so a transient GET failure on a
live object would drop it for good: change `pruned` to list first and return
whether it confirmed the prune, or add a helper that does. Test with
`deny_missing` for both a time lookup and an exact-group fetch, and a transient
GET failure on a listed object that keeps its index entry. The fixing PR
lists `- [moq-dev/moq#9918](https://github.com/moq-dev/moq/pull/9918) - left the reader reconciling only NotFound, so a pruned object on a store that answers 403 refuses reads (found by reviewer)` under `## Caused by`.

Public API: none. Wire: none.
