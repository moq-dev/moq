# [S] Follow swole PROTOCOL 2 and bench --report v4

## Goal

Update `moq`'s pinned `swole` runner (`flake.nix`/`flake.lock`) and harness crate (`Cargo.toml`/`Cargo.lock`) together to PROTOCOL 2 and `bench --report` v4, and update `bench/kuic.py`, `sh/gh/bench-report.py`, and their unit tests to consume schema v4 and handle `"verdict": "unresolved"` cleanly without silently treating withheld verdicts as unchanged or falsely flagging them as regressions.

Non-goals: changing benchmark workloads, modifying `kuic` instruction budgets, or changing `swole`'s statistical thresholds.

## Plan

Upstream `swole` PR [kixel-ai/swole#408](https://github.com/kixel-ai/swole/pull/408) already landed on `kixel-ai/swole` `main` as `f71ab4f5698518430d13efc46183c6b5597a4a29`, so this quest is ready to start immediately.

`bench --report` v4 contract (from `kixel-ai/swole` `docs/reference.md` and `#12459`):

- Top-level `"schema_version": 4` and top-level `"clock_resolution_ns"` (top-level only, not duplicated on `change`).
- Per-row `"windows"` recording each measured side's timing window (`{"window":"sample"}`, `{"window":"call","reasons":[...]}` with reasons from `setup`/`before`/`after`/`input_drop`/`output_drop`, or `{"window":"own"}`).
- `change.verdict` adds `"unresolved"` alongside `"unchanged"`, `"slower"`, and `"faster"`. When `"verdict": "unresolved"`, `change` retains diagnostic `value`, `lower`, `upper`, and `unit`, and adds `"reason"` (`"mixed_window"` or `"short_per_call_window"`).

Implementation:

1. **Bump runner and harness together:** update the `swole` input in `flake.lock` and the `swole` git revision in root `Cargo.toml` (plus `Cargo.lock`, `rs/Cargo.nix`, and `cargo hakari generate` if affected) to the same PROTOCOL 2 commit at or past `f71ab4f5698518430d13efc46183c6b5597a4a29`, keeping `sh/gh/nightly.test.py`'s `test_swole_library_and_runner_share_a_revision` passing.
2. **Update `bench/kuic.py`, `bench/kuic.test.py`, and `bench/README.md`:**
   - Update `Timed` and `timed()` to accept `"unresolved"` alongside `"unchanged"`, `"slower"`, and `"faster"` (refusing unknown verdicts), capturing `change.get("reason")` and per-row `windows`.
   - Keep `Timed.miss` true only for `"slower"` (matching upstream [kixel-ai/swole#408](https://github.com/kixel-ai/swole/pull/408), which withholds directional verdicts for `unresolved` rows rather than flagging them as regressions), and render `"unresolved"` explicitly in `markdown()` with its `reason` (e.g., `unresolved (mixed_window)` / `unresolved (short_per_call_window)`) and side window summary so callers immediately see why the timing verdict was withheld.
   - Update `bench/README.md` (where `swole bench`'s verdict set is documented) to cover `unresolved`.
   - Add tests in `bench/kuic.test.py` covering `schema_version: 4`, top-level `clock_resolution_ns`, per-row `windows`, `"mixed_window"`, `"short_per_call_window"`, and unknown-verdict refusal.
3. **Update `sh/gh/bench-report.py` and `sh/gh/bench-report.test.py`:**
   - Update `swole_reports()` (which currently rejects `schema_version` outside `(2, 3)`) to accept `schema_version` 4 alongside `(2, 3)`.
   - In `paired()`, check `benchmark["change"].get("verdict") == "unresolved"` before recomputing the 10% threshold in `verdict(change)` so unresolved rows (which still carry diagnostic `value`/`lower`/`upper`) are never misclassified as `regression` or `faster` and never fail `gate()`. Record their `reason` and surface them in an open, non-failing section in `PAIRED_SECTIONS` so withheld verdicts stay visible without breaking weekly runs on coarse-clock hosts.
   - Update `sh/gh/bench-report.test.py` (which currently asserts `schema_version: 4` is rejected) to test v4 acceptance and `"unresolved"` handling in `paired()`, `gate()`, and `paired_section()`.
4. **Protocol 1 -> 2 comparison rollout (including `release` and weekly baselines):**
   - Raising `SWOLE_PROTOCOL` from 1 to 2 means any paired `swole sim <base>` or `swole bench <base>` comparing against a protocol-1 commit refuses the base harness (while `nightly.test.py` requires runner and harness to move in the same PR).
   - Validate the bump PR on `main` with unpaired `just rs instructions run` (on x86_64 Linux) and the Python test suites (`bench/kuic.test.py`, `sh/gh/bench-report.test.py`, `sh/gh/nightly.test.py`) rather than paired comparison against protocol-1 `main`.
   - **Pre-release `origin/release` pairing:** because `RELEASE.md` requires `just bench-kuic compare --hardware --base origin/release` (and `just bench` / `bench-relay origin/release`) before cuts, follow this PR with a bench-only backport of the `swole` PROTOCOL 2 bump onto `release` (per `RELEASE.md`'s bench-only backport rule, as done for the Criterion-to-swole migration) before the next release cut that touches `kuic` or runs paired `origin/release` benchmarks.
   - **First weekly/nightly after landing:** the first paired nightly/weekly run after this bump lands on `main` will pair against the previous protocol-1 nightly commit, causing `sh/gh/nightly.sh` to fall back to `unpaired` and `bench-report.py gate()` to fail once (expected one-time protocol-boundary transition; optionally dispatch an unpaired baseline run right after landing so the next scheduled weekly pairs cleanly against a PROTOCOL 2 commit).

Public API: none. Wire: none.

## Closes

- [#12459](https://github.com/moq-dev/moq/issues/12459)
