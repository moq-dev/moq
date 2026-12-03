# [S] moq-video's failed-drain test cannot hang

## Goal

`moq-video`'s `encode::capture::tests::publish::a_failed_drain_costs_only_its_rendition` passes reliably in Nightly's `--workspace --all-features` Features run, and a regression fails it promptly instead of hanging until nextest kills it.

## Plan

Imported 2026-12-03 (maintainer, `/quest-import`) as a child of `test-flakes-5`, from [moq-dev/moq#10467](https://github.com/moq-dev/moq/issues/10467). It hung 120 s in Nightly [47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793) on Linux ARM64 (`a23ea8cc17`). Locally on x86_64 it passed 200 of 200 runs pinned to one core.

Leads:
- The test runs inside `local()`, whose `spawn_blocking` keeps paused tokio time from auto-advancing, so a wait that needs a timer hangs in real time instead of failing.
- `probe::lose_tail()` sets a process-wide flag that the next `flush` of any `Pipelined` encoder consumes. If the scaled rendition's drain lands after the second viewer subscribes, the failed flush can lose frame 12 s, and `while starts.last() != Some(&(first + 12_000_000))` waits forever. This is unconfirmed: try to force that ordering (e.g. a delay injected into the scaled rendition's drain) before fixing it.

Fix the cause found, e.g. scope the probe to one encoder. Also make the loop fail on a wrong frame rather than spin. If it reproduces only on ARM64, ask for a run on an ARM64 host.

Public API: none. Wire: none.

## Closes

- [#10467](https://github.com/moq-dev/moq/issues/10467)
