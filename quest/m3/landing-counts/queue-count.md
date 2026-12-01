# [M] The merge queue counts each Rust landing against its parent

## Goal

`.github/workflows/queue-build.yml` counts, after `just ci` passes, the instructions of each counted bench the landing could move, under `swole sim` against `merge_group.base_sha`. It uploads a `landing-counts` artifact holding:

- swole's compare table;
- both sides' `metrics.json`;
- a verdict file listing every row over the bound, or the error that stopped the count.

A regression or a failed count never fails the `Merge queue / CI` context. A landing that moves no counted bench's packages counts nothing and uploads an empty verdict.

## Plan

Settled in the [epic](/quest/m3/landing-counts/README.md): the 1% bound for exact rows, beyond-spread for sampled rows, and a failure that is reported rather than gating.

Guidance, for the implementer to confirm against the tree:

- **Selection.** Count the targets in `sh/rs/instructions.sh`'s list whose package changed, or depends on a package that changed, using `cargo metadata` at the head. Count all of them when `Cargo.lock`, the toolchain, `flake.lock`, `sh/rs/instructions.sh`, or a Cargo config changed. Use the dispatcher's own diff against `BASE` (`sh/dispatch.sh`) instead of a second diff of your own.
- **Counting.** Run `just rs instructions compare "$BASE"` with `--benchmarks` naming the selection. Its worktree under `~/.cache/swole` persists on the self-hosted runner, so the base side is usually the previous landing's head and already warm. Run it at the runner's core count: exact counts don't follow load once [repeatable-instruction-counts](/quest/m3/repeatable-instruction-counts.md) lands. Check whether the pinned swole reuses the base's earlier results ([kixel-ai/swole#65](https://github.com/kixel-ai/swole/pull/65)) and names the functions behind each change. If not, bump the pin (`flake.lock`) in this PR. The pin was 266 commits behind swole's `main` on 2026-12-01.
- **Verdict.** A small script, with its own `*.test.py`, reads both `metrics.json` files and writes the verdict. It lists each row over the bound: bench, measure, base, head, and change. Record which PR landed (from the merge group's head ref) so the fixer needs no lookup.
  - When the two sides' fingerprints differ (a swole or Valgrind bump), write "series restarted" rather than an error. Comparing across fingerprints is meaningless, and the landing is the bump itself.
  - When the count fails, still write the verdict, with the error and the log path. Upload the artifact with `if: ${{ !cancelled() }}`, so the fixer always has something to read.
- **Never failing the build.** Give the count step its own timeout, derived from the job's 80-minute backstop minus `just ci`'s worst case. Mark it `continue-on-error`, so its failure shows on the run without failing the context.
- **Cost.** It adds minutes to every Rust landing, since the queue builds one group at a time. Expect a few minutes for a crate's targets, more for a change under `moq-net` or `kio` that selects most of them: today swole counts each CodSpeed bench five times ([bench-harness](/quest/m5/bench-harness.md) makes that once). Record measured times for a kuic-only landing and a `moq-net` landing in the PR's Validation. Cut the selection if it doesn't fit, rather than silently dropping rows.
- **Runner group.** The `moq-queue` runner group admits only this workflow and Nightly at `main`. So the step runs inside the existing `build` job, and this PR's edit runs only after it lands. Verify on the first real landings after merge, then on one PR through the queue that touches kuic.

Public API: none. Wire: none.

## Required

- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - a count that moves between runs of the same code would file false regressions
