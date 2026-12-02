# [M] Nested fronts keep a bounded record over lite-05/06 sparse keys

## Goal

A front reading another front as its copy (an outer front served by an inner
front's logical track) keeps both readers' records bounded on a steady
sparse-key track whose upstream speaks `moq-lite-05`/`06`, where the keys
between groups arrive as superseded drops rather than declared skips. This
holds for an outer ordered reader as well as an arrival-order one.

## Plan

Found on [moq-dev/moq#10177](https://github.com/moq-dev/moq/pull/10177), which
coalesces those drops for a single front's ordered reader
(`resume::Reader::pass_drop`). With nested fronts, both pools still grew one
run per group, over 300 groups with a 200 ms budget and roomy pools, with or
without that change. The inner front's reader reads in arrival order. Its
budget fold (`forget_past_budget`) covers the keys between groups, so its
`next_drop` passes the superseded run silently, and the outer reader never
sees it to coalesce.

- Reproduce it as a test beside
  `an_ordered_front_reader_coalesces_the_keys_between_groups_in_logical_reported`
  (`rs/moq-net/src/model/resume.rs`), with the source behind two fronts.
- Pass a covered superseded run on to whoever polls the inner reader's drops
  when its keys were folded by the budget rather than handed out (see
  `Delivered::unreported`). A wire publisher (`TrackRun`) then forwards it too,
  instead of waiting for `drop_unserved` at the end.
- Check `/verify-subscribe` if a relay's drop forwarding changes.

## Related

- [Steady sparse-key export over lite-06](/quest/m1/lite06-sparse-skips.md) - the single-front case
