# [S] Measure and narrow local just test interop --all wall time

## Goal

Profile `just test interop --all` (the slowest single local agent command at ~12.2 min median across 394 runs in [#10647](https://github.com/moq-dev/moq/issues/10647)) and add automatic or diff-scoped narrowing and parallel sharding so local verification only runs the affected implementations and finishes in a fraction of the time while preserving full-matrix coverage when `--all` is requested.

## Plan

- Measure where `just test interop --all` spends its wall time (builds vs server startup vs matrix cells).
- Narrow or shard the interop matrix for local runs without weakening the full `--all` check for wire, `moq-ffi`, and gateway changes.
- Record before/after wall times in the closing PR.

## Related

- [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) - owns [#10647](https://github.com/moq-dev/moq/issues/10647) alongside `quest.toml` caching in [adopt-swole-runner](/quest/m4/dev-loops/adopt-swole-runner.md)
