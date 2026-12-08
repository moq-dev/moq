# [S] Reject bufferbloat turnaround plateaus in moq-mux lag hold

## Goal

Tighten `moq-mux`'s lag-hold plateau check (`rs/moq-mux/src/jitter.rs`) so a bufferbloat growth-then-drain turnaround straddling one hold window is not misread as a steady pause and does not trigger a false `Error::Drift` on a young export, verified with a deterministic ramp-then-drain reproducer, without changing `--delay` CLI/config or drift thresholds.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11116](https://github.com/moq-dev/moq/issues/11116) (follow-up to [moq-dev/moq#10012](https://github.com/moq-dev/moq/pull/10012)). Placed in `0.22.x-later` as a Wave 2 patch-safe internal correctness fix.

Context:
- `#10012` checks whether lag held steady by comparing the least-queued frame in Q4 against Q1 of the hold window (within `STEP/4 + PACE`, 5%).
- When a bufferbloat ramp-up and drain straddle one hold (for example 5 s ramp to +420 ms followed by 5 s drain across a 10 s hold), Q1 and Q4 match (~+200 ms) while Q2/Q3 peak around +420 ms. The hold re-anchors at peak lag, and the remaining drain arrives ~9% fast and aborts a young export (whose drift window has not filled yet) with `Error::Drift`.

Implementation guidance:
- Inspect the interior quarters (Q2 and Q3, or max excursion across all quarters of the hold window) in `rs/moq-mux/src/jitter.rs` so a non-flat turnaround peak fails the steady-lag check and does not re-anchor as a pause.
- Add a deterministic unit test reproducing the 5 s ramp + 5 s drain straddling one hold window on a young export, confirming it no longer re-anchors or returns `Error::Drift`, while genuine pauses still re-anchor.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10012](https://github.com/moq-dev/moq/pull/10012) (`quest/m3/jitter-lag-step.md`) merges to `main`. Check with `gh pr view 10012 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11116](https://github.com/moq-dev/moq/issues/11116)
