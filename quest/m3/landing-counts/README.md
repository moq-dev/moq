# Every landing's instruction counts, named and release-blocking

## Goal

Every Rust landing on `main` is counted within about six hours by a Nightly batch suite, which compares exact swole instruction counts at the ends of the batch's range. A rise over 1% is bisected to the PR that landed it and filed as an m0 quest. A regression offset by an improvement in the same batch goes unnamed. Anything in m0 blocks every release through moq's m0 gate, so the regression either gets fixed, or a maintainer accepts it by deleting the quest with the decision recorded. The release checks run the same suite over the landings no batch has passed or filed yet, so nothing ships uncounted.

Non-goals:

- Counting in the merge queue. A count is not worth holding a landing, but it is worth holding a deploy.
- Hardware counters or wall-clock timing per landing. Byte-identical binaries differ by up to about 9% in cycles per instruction, from where the binary's pages land ([moq-dev/moq#10021 comment](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)). Nightly's paired timing stays weekly signal.
- Benches swole cannot count exactly (threaded, I/O). Triage bisects those locally with `swole bisect`.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of "how useful is swole, and can it identify regressions more easily"):

- ✅ Count in Nightly and block deploys, not merges (rejected: counting in the merge queue, first in the required `build` job and then as a separate queue job, since a count is "not worth blocking a merge to main, but it is worth blocking a deploy"; a post-merge job on a hosted runner, which builds cold; scoping this to kuic in [moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021); dropping it).
- ✅ The count is a `batch`-tier suite of the 6-hour [Nightly batches](/quest/m3/ci/nightly-batch.md), first planned in [moq-dev/moq#10094](https://github.com/moq-dev/moq/pull/10094). It bisects inside its range to name the landing (rejected: the weekly tier #10094 planned, whose week-long range needs a long bisect). This supersedes #10094's placement of Instructions under `weekly`.
- ✅ The release checks also run the count suite, over its range up to the candidate (rejected: batch only, which can ship the last six hours' landings uncounted).
- ✅ A quest is filed when any exact row rises more than 1%, or a sampled row rises beyond its spread (rejected: any increase, since most hot-path landings would file a quest only to accept it; per-crate bounds in a config file nobody keeps current).
- ✅ A count that fails (a bench that won't build, a swole error) fails the suite like any other suite failure.
- ✅ Anything in m0 blocks every release; see the [questline](/quest/README.md). Accepting a regression or a flake means deleting its m0 quest with the decision recorded (rejected: an accept file that the release check reads; a count-only gate).
- ✅ Delete `quest/m3/nightly-benchmarks-input.md`: its only consumer was Kixel Quest's bisector (rejected: keeping it for a future wall-clock bisector).
- ✅ This epic replaces #10021's kuic-only `landing.md`. #10021 keeps its `rs/kuic/AGENTS.md` rule for what a kuic author measures before opening a PR.

Decided 2026-12-06 (maintainer, on [moq-dev/moq#10272](https://github.com/moq-dev/moq/pull/10272#issuecomment-7463268611)):

- ✅ A batch counts its range's ends, so a regression offset by an improvement in the same batch goes unnamed (rejected: counting each landing whose packages the range touched, which multiplies the suite's cost by the range's length).
- ✅ Only batch runs advance the suite's tested history, so a release-check failure stays red until a batch has counted the landing and filed its m0 quest (rejected: a release-check run counting as tested, where kixel-ai/quest's red-suites filer files nothing for a failure the queue pins on the candidate, so a rerun of the same candidate sees an empty range and passes).
- ✅ A backport's release check has no accepted-disposition clearing: the accept file stays rejected (rejected: letting an accepted disposition for the exact release-base and candidate pair clear it).

Decided 2026-12-06 (maintainer, revisiting a review finding on [moq-dev/moq#10272](https://github.com/moq-dev/moq/pull/10272) it had accepted): ✅ a moq-owned m0 gate in the [release checks](/quest/m3/ci/release-checks.md) holds every release while `main`'s `quest/m0/` holds a quest, since kixel-ai/quest dropped its `quest check --release` on 2026-12-04 and a red batch moves the tested history past its range (rejected: accepting that a release count rerun after that batch passes on an empty range while the regression's quest is open).

Why, from the evaluation done the same day:

- **swole's exact counts settled every real question:**
  - Multipath's cost was caught before merge ([moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)).
  - The counts corrected Nightly's wall clock: +11% was really +2.3% ([moq-dev/moq#9747](https://github.com/moq-dev/moq/pull/9747)), and +27% was really +1.5% ([moq-dev/moq#9272](https://github.com/moq-dev/moq/pull/9272)).
  - Agent triage settled 16 real regressions from 10-27 to 12-01 (9 fixed, 7 accepted), typically filed a day after landing and settled within about 2 days. Its first suspect was sometimes wrong.
- **The automated loop never produced anything acted on.** Kixel Quest's filer and bisector opened 51 bot PRs and none merged. Every regression it filed came from CodSpeed, none from swole, and all 64 bisect branches failed, because each step dispatched a whole Nightly or Instructions run. It was retired in [kixel-ai/kixel.quest#312](https://github.com/kixel-ai/kixel.quest/pull/312) on 2026-11-30. Since then nothing reads the nightly counts.
- **Counting in one run fixes that.** Counting both ends of a range in one run, from one swole worktree, needs no stored series and no matching fingerprints across runs. `swole bisect` then halves the range locally, counting only the regressed benchmark at each step.

This README's own work, after the children:

- Confirm end to end on real batches. Check that one regressing landing produced an m0 quest naming its PR, with swole's table and the functions that moved, and that a release candidate was held until that quest was deleted. Use a landing that happens to regress if one occurs; otherwise land a scratch change that adds a loop to one counted bench, then revert it.
- Describe the flow in `bench/README.md`'s "Instruction counts" and "Kixel Quest" sections. The PR author's own `just rs instructions compare origin/main` stays the way to see a cost before landing.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: the [red suites](https://github.com/kixel-ai/quest/blob/8ecc1f2b54df223f5f6583c25ddc630e9b741017/quest/m0/ci/red-suites.md) filer's quest lists the failing tests, the first failing run, and the range, but not the count suite's bisected PR and moved rows, which this epic's end-to-end check expects. The jobs API omits a job's step summary, so check that kixel-ai/quest plans downloading the count suite's uploaded report artifact and copying its culprit PR, moved rows, and swole table into the filed quest. The [release count](/quest/m3/landing-counts/release-count.md) also needs one filed quest per red run of the count suite, naming the suite and that run's ID.

## Related

- [kixel-ai/quest's red suites](https://github.com/kixel-ai/quest/blob/8ecc1f2b54df223f5f6583c25ddc630e9b741017/quest/m0/ci/red-suites.md) - files a red Nightly batch suite as an m0 quest naming its failing tests and range
- [Every release candidate runs moq's release checks](/quest/m3/ci/release-checks.md) - its m0 gate holds every release while `main`'s `quest/m0/` holds any quest
- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - the count suite needs it first
- [Move the benches to swole's harness](/quest/m5/bench-harness.md) - counts a single-threaded bench once instead of five times, which makes each range cheaper
