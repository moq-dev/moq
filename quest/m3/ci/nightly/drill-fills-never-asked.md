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
time-range drop accounting through relays"). Its parent `f927cdb708` still
fails with `Unanswered`.

#10307 reworked `rs/moq-net/src/lite/subscriber.rs`, `fills.rs`
(`finish_feed` replaced `take_held`), `model/track.rs`, and `model/resume.rs`.
After it, one of two things holds. Find out which first, from the drill's own
counts (how many groups the live subscription skipped, and how each one
arrived):

- The skipped groups reach the subscriber by a second path the mutation leaves
  in place, such as a per-run recovery on a finished feed. Extend the mutation,
  or add a second one, so that every path asking upstream for an owed group is
  removed, and keep `expect: Unanswered`.
- The live subscription no longer skips groups on loopback, so the drill never
  recovers anything. Change the drill's load so loopback still produces gaps, or
  retarget the mutation at a drill that does (the impaired lane already fails
  with `ingress burst never completed` under another mutation).

If the drill reveals a real recovery bug in #10307, fix it in moq-net here, along
with `js/net/src/lite/subscriber.ts` if #10307's JS half has the same bug.

Public API: none. Wire: none.

## Related

- [Drill sensitivity coverage](/quest/m3/drill-sensitivity-coverage.md) - the
  other drills no mutation fails yet
