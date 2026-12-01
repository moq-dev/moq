# [S] Retire the nightly Instructions workflow

## Goal

`.github/workflows/codspeed.yml` (the "Instructions" workflow) is deleted. So are its `benchmarks` dispatch input and every place that describes Kixel Quest bisecting through it:

- `bench/README.md`'s "Instruction counts" and "Kixel Quest" sections;
- `sh/rs/instructions.sh`'s `--benchmarks` comment about bisect steps;
- the "Instructions" entry in [retire-alert-workflow](/quest/m3/retire-alert-workflow.md)'s list.

`just rs instructions` stays as the local tool, and the queue's per-landing counts replace the nightly ones.

## Plan

Decided 2026-12-01 in the [epic](/quest/m3/landing-counts/README.md): delete it once queue counts have run for a week.

- Start once `queue-count` has landed and at least seven days of queue runs have uploaded `landing-counts`. Check with `gh run list --workflow Queue`, then download one artifact to confirm.
- Nothing else reads the nightly `kixel-metrics` from this workflow. Kixel Quest's bisector was retired in [kixel-ai/kixel.quest#312](https://github.com/kixel-ai/kixel.quest/pull/312), and Nightly uploads its own. Grep for `Instructions` and `codspeed.yml` across `.github/`, `sh/`, `bench/`, `doc/`, and `quest/` to find stale mentions.
- The `--allow-missing` option and the `--benchmarks` target selection in `sh/rs/instructions.sh` stay only if the queue's selection uses them.

Public API: none. Wire: none.

## Required

- [The merge queue counts each Rust landing against its parent](/quest/m3/landing-counts/queue-count.md) - its counts replace the nightly ones
