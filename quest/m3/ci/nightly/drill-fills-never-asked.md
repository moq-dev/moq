# [S] The cluster drill fails again under the fills-never-asked mutation

## Goal

`just test drill-sensitivity fills-never-asked` passes again:
`bursts_cross_a_cluster::loopback` fails with `Unanswered` when the edge relay
never asks upstream for a group a fill owes, so `Tests (test drill-sensitivity)`
goes green on Nightly. The drill must watch that recovery. Deleting the mutation
or loosening its `expect` is not a fix.

## Plan

Found in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)
(`a23ea8cc17`): `bursts_cross_a_cluster::loopback still passed with
'fills-never-asked' applied`. It was green on 12-02 (`8d36b4c11a`). Reproduced on
`main` at `326b407b56` with
`nix develop --command just test drill-sensitivity --no-baseline fills-never-asked`.
A `git bisect` over that command landed on `499672ad14`,
[moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307) ("preserve
time-range drop accounting through relays"). Its parent `422989118d` still
fails with `Unanswered`.

#10307 reworked moq-net's lite subscriber and publisher, fills, track model,
resume, and subscription window, plus their JS counterparts. The mutated drill
still passes, and it asserts gaps and requires every group to end up `Live` or
`Fetched`, so the subscriber did miss groups and recovered them. Find where each
recovered group came from:

- The edge relay already held it, because something since #10307 brings
  skipped groups into the edge's cache without a fill asking (for example, the
  live subscription's ranges now carry them). Then this drill no longer needs
  the edge to ask upstream. Make the drill's gaps fall outside what the edge
  holds, or retarget the mutation to the path that now fills the cache.
- The edge asked upstream by a second path the mutation leaves in place, such
  as a per-run recovery on a finished feed. Extend the mutation so it removes
  every path that asks upstream for an owed group, and keep
  `expect: Unanswered`. A `Recovery` mutation added here also closes that item
  in [drill sensitivity coverage](/quest/m3/drill-sensitivity-coverage.md), so
  edit that quest in the same PR.

If the drill reveals a real recovery bug in #10307, fix it in moq-net here, along
with `js/net/src/lite/subscriber.ts` if #10307's JS half has the same bug.

Public API: none. Wire: none.

## Related

- [Drill sensitivity coverage](/quest/m3/drill-sensitivity-coverage.md) - the
  other drills no mutation fails yet
