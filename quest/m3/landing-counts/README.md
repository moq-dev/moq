# Every landing's instruction counts, checked in the merge queue

## Goal

Every Rust landing on `main` gets exact swole instruction counts against its parent, measured on the tree the merge queue tested. When a counted row rises more than 1%, or the count itself fails, a quest is filed that names the landing's PR and asks to investigate, fix, or accept it. The landing itself is never blocked.

A regression is then named within the hour of landing, not a day or more later by Nightly triage, and nobody has to bisect a counted bench.

Non-goals:

- Gating the merge queue on counts. Benchmarks never gate the queue (decided 2026-10-20).
- Hardware counters or wall-clock timing per landing. Byte-identical binaries differ by up to about 9% in cycles per instruction, from where the binary's pages land ([moq-dev/moq#10021 comment](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)).
- Benches swole cannot count exactly (threaded, I/O). Nightly's paired timing and triage keep those. Triage bisects them locally with `swole bisect`.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of "how useful is swole, and can it identify regressions more easily"):

- ✅ Count in the merge queue and file a quest for each regression, without blocking the landing (rejected: gating the queue on counts; scoping this to kuic in [moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021); dropping it and keeping only Nightly triage).
- ✅ A quest is filed when any exact row rises more than 1%, or a sampled row rises beyond its spread (rejected: any increase, since most hot-path landings would file a quest only to accept it; per-crate bounds in a config file nobody keeps current).
- ✅ A count that fails (a bench that won't build, a swole error, or a timeout) files a quest and lets the landing proceed (rejected: failing the build, which would make benches a merge gate and reverse the 2026-11-05 decision).
- ✅ Delete the nightly Instructions workflow once queue counts have run for a week (rejected: keeping it to catch cumulative drift, which needs a reader nothing provides; deleting it right away).
- ✅ Delete `quest/m3/nightly-benchmarks-input.md`: its only consumer was Kixel Quest's bisector (rejected: keeping it for a future wall-clock bisector).
- ✅ This epic replaces #10021's kuic-only `landing.md`. #10021 keeps its `rs/kuic/AGENTS.md` rule for what a kuic author measures before opening a PR.

Why, from the evaluation done the same day:

- **swole's exact counts settled every real question:**
  - Multipath's cost was caught before merge ([moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)).
  - The counts corrected Nightly's wall clock: +11% was really +2.3% ([moq-dev/moq#9747](https://github.com/moq-dev/moq/pull/9747)), and +27% was really +1.5% ([moq-dev/moq#9272](https://github.com/moq-dev/moq/pull/9272)).
  - Agent triage settled 16 real regressions from 10-27 to 12-01 (9 fixed, 7 accepted), typically filed a day after landing and settled within about 2 days. Its first suspect was sometimes wrong.
- **The automated loop never produced anything acted on.** Kixel Quest's filer and bisector opened 51 bot PRs and none merged. Every regression it filed came from CodSpeed, none from swole, and all 64 bisect branches failed. It was retired in [kixel-ai/kixel.quest#312](https://github.com/kixel-ai/kixel.quest/pull/312) on 2026-11-30. Since then nothing reads the nightly counts.
- **The queue is the right place to count.** It already builds each landing on `merge_group.base_sha`, one group at a time, with a warm target. So parent and landing are compared exactly, on one runner, from one swole worktree, and no other job rebuilds the tree.

This README's own work, after the children:

- Confirm end to end on real landings. Check that one regressing landing produced a quest naming its PR, with swole's table and the functions that moved. Check that a landing with no counted change filed nothing. Use a landing that happens to regress if one occurs; otherwise take a scratch PR that adds a loop to one counted bench through the queue, then revert it.
- Describe the flow in `CONTRIBUTING.md`, beside the fixer paragraph, and in `bench/README.md`'s "Instruction counts" and "Kixel Quest" sections. The PR author's own `just rs instructions compare origin/main` stays the way to see a cost before landing.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: the queue watcher reads a merged group's `landing-counts` artifact and runs the land fixer to file a quest PR when it reports a regression or an error. Check that kixel-ai/quest's quest tree has this work planned or shipped (planned from moq-dev/moq's `quest/m3/landing-counts/` follow-up).

## Related

- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - the queue count needs it first
- [Move the benches to swole's harness](/quest/m5/bench-harness.md) - counts a single-threaded bench once instead of five times, which makes each landing's count cheaper
