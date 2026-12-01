# [S] Features finishes well inside its job limit

## Goal

Nightly's `features / Features (rs features)` job (`.github/workflows/features.yml`, `just rs features`) finishes every scheduled run with at least a quarter of its 60-minute `timeout-minutes` to spare, without raising the limit and without losing coverage no other Nightly job provides.

## Plan

Found by the 2026-11-30 triage. Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`) cancelled the job at its 60-minute limit, 10,563 of 14,322 tests into its last phase, the workspace `cargo nextest run` with the workspace-hack disabled. The same step had already recorded the rustdoc failure [moq-dev/moq#10070](https://github.com/moq-dev/moq/pull/10070) fixed. That failure did not cause the overrun: `sh/checks.sh` runs every phase and reports at the end. The job has grown for ten nights, with no single culprit PR:

| Night | Run | Minutes |
| ----- | --- | ------- |
| 11-20 | [44767045952](https://github.com/moq-dev/moq/actions/runs/44767045952) | 42 |
| 11-23 | [45242597151](https://github.com/moq-dev/moq/actions/runs/45242597151) | 46 |
| 11-25 | [45667362304](https://github.com/moq-dev/moq/actions/runs/45667362304) | 57 |
| 11-26 | [45867457463](https://github.com/moq-dev/moq/actions/runs/45867457463) | 51 |
| 11-29 | [46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323) | 56 |
| 11-30 | [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) | 60+ (cancelled) |

Phases on 11-30, read from the `checks:` lines of the job log:

- `net-features` (clippy, docs, nextest of moq-net without default features): 4 min
- `coroutines` and the per-crate no-default-feature docs: 10 min
- `quic-features`: 1 min
- `media-features` (moq-video, moq-transcode, and moq-audio feature checks and tests): 14 min
- moq-cli capture tests, the auth, hls, rtmp, and webrtc checks, workspace clippy and docs: 15 min
- the workspace nextest: 12 min compiling, then cancelled 2 minutes into its tests

The B2 cache answered `503 SlowDown` and `500` throughout that run, so some of the 11-30 time is cache throttling (see [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)). The trend predates that.

Agent recommendation (2026-11-30, for review in the planning PR): split the job along its phases rather than raise `timeout-minutes`. The workflow already has a `recipe` matrix of one entry, and the phases compile disjoint feature sets that share few artifacts. Raising the limit would only hide the next ten nights of growth. Before splitting, check whether any phase repeats a build or test that another Nightly job already runs on the same tree (the workspace nextest against `Tests`, the docs against Gate), and delete the repeat instead of moving it. Report each new job's minutes over two scheduled runs.

Public API: none. Wire: none.
