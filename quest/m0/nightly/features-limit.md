# [M] Features finishes inside its job limit

## Goal

`features.yml`'s `Features (rs features)` finishes well inside its 60-minute `timeout-minutes` on every scheduled run and release-check run, by splitting its phases across parallel jobs and deleting any phase another release check already runs on the same tree, never by raising the limit.

## Plan

Found 2026-11-30 by the triage of Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170) (`64ff4bb1d2`): cancelled at its 60-minute limit during the workspace nextest, after ten nights of growth. Features is one of [moq's release checks](/quest/m0/release-checks.md), so while it overruns, no release candidate passes them.

Measured from the `checks:` lines of its 11-30 log: `net-features` 4 min, `coroutines` and per-crate docs 10, `quic-features` 1, `media-features` 14, the moq-cli capture tests and other crate checks 9, workspace clippy and docs 6, and the workspace nextest 12 minutes compiling before 14,322 tests (cancelled 2 minutes in). The job grew from 42 minutes on 11-20 ([44767045952](https://github.com/moq-dev/moq/actions/runs/44767045952)) to 56 on 11-29 ([46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323)), with no single culprit PR, and B2 answered `503 SlowDown` through the 11-30 run.

Split along those phases; the workflow already has a one-entry `recipe` matrix. Split phases into parallel jobs; delete none. The all-features workspace nextest and `cargo doc --all-features`, run after `cargo hakari disable && cargo update --workspace`, are moq's only all-features and latest-semver-dependency runs, since Gate and the `Tests` lanes run default features on the locked tree. Moving the shards to self-hosted runners with `mbx` is [release-checks-fast](/quest/m3/ci/release-checks-fast.md)'s.

Public API: none. Wire: none.
