# [XS] Tier TLA+ configs into quick iteration and full gate runs

## Goal

`sh/tla.sh` supports a `\* Tier: full` config header so `just test tla` runs only quick configs by default during spec iteration, while `just test tla --full` (wired into Nightly's sharded TLA+ job, never the `just ci` merge gate) runs every config, preventing multi-hour TLC reruns on every spec edit.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10421](https://github.com/moq-dev/moq/issues/10421)): ✅ add a `\* Tier: full` convention to `sh/tla.sh` with default quick runs and `--full` wired into `just ci` and Nightly (rejected: docs and verify skills only without changing `sh/tla.sh`).

Changed 2026-12-03 (maintainer, review of [moq-dev/moq#10453](https://github.com/moq-dev/moq/pull/10453)): ✅ `--full` runs only in Nightly's sharded TLA+ job and on demand (rejected: also `just ci`, since `just ci` runs no TLC today and full runs take up to ~100 min per config, past the merge queue's 80 min job limit; also release checks, which would add hours to every cut).

In one agent session iterating on `rs/moq-net/verify/subscribe` and `verify/resume`, `just test tla "rs/moq-net/verify/subscribe/*.cfg"` burned 7.6 core-hours because each spec edit invalidated `TLA_CACHE` for every large config in the glob.

Guidance:

- Parse `\* Tier: full` (beside `\* Simulate:`) in `sh/tla.sh`; skip `full`-tier configs unless `--full` is passed, or when a caller explicitly names a single config file (decide cleanly in `sh/tla.sh` and cover both cases in `sh/tla.test.py`).
- Tag the large, multi-minute configs under `rs/moq-net/verify/` (e.g. `SubscribeAccounting.cfg`, `SubscribeDedupThree.cfg`, `ResumeReader.cfg`, `Evict.cfg`, `SkipThree.cfg`, and any other large configs) with `\* Tier: full`, keeping `*Quick.cfg` and fast configs in the default tier.
- Wire `--full` into Nightly's sharded TLA+ job (`.github/workflows/nightly.yml` `tla`) so full verification never skips a config, keeping `just ci` free of TLC, and update the verify README / `verify-*` skill notes to describe `just test tla` vs `just test tla --full`.

Public API: none. Wire: none.

## Closes

- [#10421](https://github.com/moq-dev/moq/issues/10421)
