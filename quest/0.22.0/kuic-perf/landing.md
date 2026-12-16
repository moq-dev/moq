# [S] Each landing that can move kuic is counted against its parent

## Goal

Right after a landing that can move kuic's counts reaches `main`, an exact
instruction count of kuic's counted rows runs against that landing's
parent. A row over the bound (beyond any row-specific increase explicitly
accepted on that PR) names that PR, its moved rows, and the
functions that moved, and files a `0` quest, without a bisect. Nothing
gates the merge queue.

Non-goals: hardware counters or wall-clock timing per landing (the
[nightly series](/quest/m4/perf/kuic-series.md) and pre-release
[performance audit](/quest/0.22.x/audit-perf.md) cover those); other
crates, which [the batch count](/quest/0.22.0/landing-counts/batch-count.md)
covers.

## Plan

Decided 2026-12-06 (maintainer, /quest-run, on
[moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021#issuecomment-7459624807)):
✅ count every landing that can move kuic on `main` right after it lands,
each against its parent, so a regression names its PR without a bisect;
nothing gates the merge queue, so the 2026-10-20 "benchmarks never gate the
queue" decision ([the performance audit](/quest/0.22.x/audit-perf.md)) stands
(rejected: gating the queue on the exact count for kuic PRs; the rule and
the nightly series alone). The maintainer's concern, from the pick round of
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7283310247),
was that a nightly job alone makes regressions hard to pin to a change at
the pace of agent-written PRs. This is newer than
[landing counts](/quest/0.22.0/landing-counts/README.md)' 2026-12-01 rejection
of a kuic-scoped post-merge count, and wins for kuic.

Guidance, for the implementer to confirm against the tree:

- **Trigger** on a push to `main` whose diff touches what can move kuic's
  counts: `rs/kuic/**`, the workspace crates it builds on, `Cargo.lock`
  (a dependency bump moved a row during planning), the root `Cargo.toml`
  (its release profile sets LTO and codegen units), the toolchain,
  `flake.lock`, the swole pin, and `sh/rs/instructions.sh`. One run per
  landing; a landing that touches none of these runs nothing.
- **Count** with `just bench-kuic count --base <parent>`, the command's
  instruction half and its bounds (`bench/README.md`, kuic), head against the landing's parent
  (`HEAD^` of the squash commit), so the rule, the author's run, and this
  count agree by construction. Control rows unmoved unless the landing
  touched their code, and negotiated rows within their budgets. A row with
  every opt-in extension unnegotiated has no bound against its base since
  the maintainer removed kuic's 1% per-row budget
  ([moq-dev/moq#11565](https://github.com/moq-dev/moq/pull/11565#issuecomment-7676555344));
  what the landing count flags for those rows is under `## Waiting`.
- **Where it runs.** Decided 2026-12-07 (maintainer, `/quest-plan` backlog
  audit): ✅ run on the generic `public` runner pool (per
  [ci/README.md](/quest/0.22.0/ci/README.md)'s 2026-12-06 rule banning per-repo
  pinned runners) rather than pinning a dedicated repository runner (rejected:
  pinning a dedicated per-repo runner; deleting this quest in favor of
  `batch-count.md` alone). Instruction builds export `MBX_DISABLE=1`
  (`sh/rs/instructions.sh:41`, per `rs/kuic/AGENTS.md:8`), so shared `mbx`
  caches never serve them: a `public` host that lacks a kept local
  `target/instructions` worktree pays a cold two-sided fat-LTO build (a few
  minutes to ~10 minutes depending on runner load), while a host that happens
  to reuse its local `target/instructions` builds a warm side in about a minute
  and counts in half a minute on 24 threads.
- **A miss** names the PR (from the squash commit's subject), the rows,
  and the functions that moved (Callgrind diff of the symbol builds), and
  fails the workflow. Kixel Quest's `quest land` files that red run in
  `0` (the first milestone in `comparePaths` order), the way it files a red release check or Nightly batch suite: today
  it files only those two, so this quest extends kixel-ai/quest's
  [red suites](https://github.com/kixel-ai/quest/blob/8ecc1f2b54df223f5f6583c25ddc630e9b741017/quest/m0/ci/red-suites.md)
  filer to the landing count (a kixel-ai/quest PR, or an issue there if
  it cannot land one). The questline's `0` list in `quest/README.md` names
  the landing count. The quest holds every release until fixed, or until
  a maintainer accepts it by deleting it with the decision recorded. Decided
  2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ suppress `0`
  filing only for the specific rows and instruction increases covered by an
  accepted cost decision posted by a write-access maintainer (in a PR review or
  comment, never plain PR body text; only for exceptions to an explicit bound);
  any row over the bound beyond its accepted allowance, or any unaccepted row,
  still fails the workflow and files a `0` quest (rejected: skipping
  the whole landing on any acceptance marker; filing `0` even on
  already-accepted rows). The [later decision](https://github.com/moq-dev/moq/pull/11562#issuecomment-7687188303)
  requires measuring and explaining ordinary increases without separate
  approval. An increase alone never blocks a merge.
- **One quest per regression.** The batch count later counts the same
  range. It skips kuic's rows for landings the landing count already
  judged (passed, filed, or accepted), so an accepted regression whose
  quest was deleted is never filed again; it still counts kuic for a
  landing the landing count missed or failed to count.
  [The batch count](/quest/0.22.0/landing-counts/batch-count.md) carries the
  same rule.
- **A failed count** (a bench that won't build, a swole error) is reported
  the same way, naming the landing; it never passes silently.
- **Hardware stays out.** Byte-identical copies of one bench binary differ
  by up to about 9% in cycles per instruction from page placement
  ([finding](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)),
  far above the fractions of a percent the exact count resolves.

Verify on the real surface: land a scratch change that adds a loop to one
counted kuic row and check its `0` quest names that PR within minutes, then
revert it and check the revert's count passes; and check a landing outside
the trigger runs nothing.

Public API: none. Wire: none.

## Waiting

- Maintainer: kuic's 1% per-row instruction budget is gone (moq-dev/moq#11565: each increase is measured and explained on its PR). What should this post-merge landing count flag for rows with every opt-in extension unnegotiated, which no longer have a bound?
  - Post the landing's risen rows on its PR, and file a `0` quest only for a control row that moved or a negotiated row over its budget (Recommended) - matches the per-PR rule, which explains rises rather than bounding them
  - File a `0` quest for a row that rose beyond the figure its PR's `## Validation` recorded - catches a landing that differs from what was reviewed, but needs the count to parse PR bodies
  - Keep a landing-only per-row bound that files a `0` quest - restores, post-merge only, the fixed threshold the maintainer removed as arbitrary
