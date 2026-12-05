# [S] A kuic regression is pinned to the PR that landed it

## Goal

When a change makes kuic slower, the PR that did it is known within
minutes of its landing, or before it, without a bisect across a night's
landings. How is the open decision below; the outcome is that no kuic
regression waits for a nightly job to be noticed and then for a search to
be blamed.

## Plan

The maintainer's concern, from the pick round of
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7283310247):
leaving it all to a nightly job makes regressions hard to pin to a change
at the pace of agent-written PRs.

What exists: the Instructions workflow counts every deterministic bench
nightly on `main` on a hosted runner, and Kixel Quest files a regression
and bisects it by dispatching that workflow per step (`bench/README.md`).
[Nightly's `benchmarks` input](/quest/m3/nightly-benchmarks-input.md)
makes a step run only what it names. A kuic regression Nightly flagged on
2026-11-29 is still being traced by hand, with code layout suspected
([wire_ack](/quest/m0/nightly/wire-ack-creep.md)).

Decided 2026-10-20 (maintainer, recorded in
[the performance audit](/quest/m3/audit-perf.md)): benchmarks never gate
the merge queue, and Nightly's paired comparison covers drift. Nightly's
benches are timed on shared runners, where paired A/A runs cross 10%
either way; an instruction count through swole's `sim` is exact. A gate on
it would not be a flaky one, but it would still be a benchmark gating the
queue, and only the maintainer revisits that decision.

Measured on the planning host: one side of kuic's 111 counted rows builds
in a minute and counts in half a minute on 24 threads, so a count against
a parent is about three minutes there. A hosted runner with four cores was
not timed.

Recommended, whichever way the decision goes:

- Trigger on what can move kuic's counts: `rs/kuic/**`, the crates it
  builds on, and `Cargo.lock`, since a dependency bump moved a row during
  planning.
- Count against the landing's own parent on `main`, with
  [the command](/quest/m3/kuic-perf/compare.md)'s bounds, so the rule, the
  author's run, and this check agree by construction.
- A miss names the PR, the rows, and the functions that moved, and files
  its quest in m0 as Nightly's regressions do. Check with
  kixel-ai/kixel.quest that a sample per landing reads as that landing's,
  not as a night's.
- Hardware counters stay out of it: they need the quiet host, and their
  noise floor (1.5% in cycles per instruction between two copies of one
  binary) is above the bound. The author's run under the rule and
  [the nightly series](/quest/m4/perf/kuic-series.md) cover them.

Public API: none. Wire: none.

## Waiting

- Maintainer: Every kuic change is to be measured before it merges, by a rule in `rs/kuic/AGENTS.md` that the author follows and records in the PR. The open question is what enforces it. Your concern is that leaving it all to a nightly job makes regressions hard to pin to a change at the pace of agent-written PRs. On 2026-10-20 you decided that benchmarks never gate the merge queue. An exact instruction count is not the noisy timing a benchmark gate usually means, but a gate on it would still revisit that decision. A hardware-counter gate is left out: it would send every kuic PR through one quiet machine whose noise is above the 1% bound. What should happen when a kuic PR lands?
  - Count every landing that can move kuic on `main`, right after it lands (Recommended) - each landing gets its own exact count against its parent, so a regression names its PR within minutes and needs no bisect; nothing gates the queue, so the 2026-10-20 decision stands; a regression is on `main` until someone reverts or fixes it
  - Gate the merge queue on the exact count for PRs that touch kuic - nothing over the bound lands without a maintainer's recorded acceptance; revisits the 2026-10-20 decision for exact counts in one crate, adds a few minutes and Valgrind to those queue builds, and needs an override for a cost that is the point
  - The rule and the nightly series alone - nothing to build; this is the arrangement the concern is about, since a night at agent pace holds many kuic landings

## Required

- [One command measures a kuic change against its merge-base](/quest/m3/kuic-perf/compare.md) - the count, its bounds, and the report a landing is checked with
