# [S] Measure what the development and merge-queue CPU cuts saved

## Goal

A before and after table of merge-queue CPU-seconds and wall-seconds, per kind of PR, shows how close the CPU reductions came to the 10x they aimed for. Whatever still dominates a row has a follow-up issue.

Non-goals: new CPU reductions, which belong to the follow-ups, and the work owned by [prune-tests](/quest/0.22.0/prune-tests/README.md) and [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md).

## Plan

This repository's planned reductions have landed, the last being Quest's batch-and-bisect merge queue. The 2026-12-10 audit of the old queue is the baseline:

| PR | Run | CPU-s | Wall |
| --- | --- | --- | --- |
| Full gate | `48690105579` | 3,875 | 523 s |
| 1-crate `Cargo.lock` | `48662832826` | 3,548 | 842 s |
| iOS video and `Cargo.lock` | `48681438527` | 2,354 | 552 s |
| `flake.lock` `quest` bump | `48692115962` | 787 | |
| 1-file doc | `48612643825` | 78 | |

- Take recent `queue-build.yml` runs of the same kinds from the merge queue's own history. Start no runs to measure.
- The queue now lands several PRs in one run, so record how many each run carried and give CPU-seconds per landed PR too.
- The aims were 200 to 400 CPU-s for a Rust PR and under 15 for a doc or lockfile PR. They are a guide, not a gate.
- Put the table in the closing PR.

Public API: none. Wire: none.

## Related

- [Prune and consolidate redundant unit tests](/quest/0.22.0/prune-tests/README.md) - test-volume pruning
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - content-addressed Rust test results
