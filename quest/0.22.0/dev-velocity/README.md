# Developer loop and CI velocity

## Goal

Cut local edit/check/test and merge-queue CI wall-time and runner cost across
`moq`'s Rust, JS/docs, FFI, tooling, and Nix build and check pipelines without
changing public APIs, wire formats, or runtime behavior.

Non-goals: runtime performance, flaky-test logic fixes, or work already tracked
in other velocity quests (such as
`/quest/0.23/moq-wire-crate.md`, `/quest/0.24/js-bun-build-dts.md`,
`/quest/0.24/release-checks-fast.md`, and `/quest/0.22.0/prune-tests-moq-net.md`).

## Plan

Every child targets a distinct structural bottleneck measured across live `main`
and `release` merge-queue runs, Cargo `--timings`, Nix closure audits, and local
`quest gate` runs, and lands in parallel unless a child explicitly sequences
behind a prerequisite orchestration split via `## Required`.

Shared verification rules for every child:

- Measure before and after via `quest gate` (and `cargo --timings`, `mbx` hit
  counts, or `nix-store -qR` as applicable) and include observed numbers in the
  PR body; never add arbitrary timing thresholds or gates.
- Keep check coverage intact unless explicitly narrowed by a settled maintainer
  decision recorded in the child's Plan.
- Run `just ci` and any affected tooling tests (`just gh test`) before marking
  ready.

Public API: none. Wire: none.
