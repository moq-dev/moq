# [M] Support swole bench report v6 and pin swole v0.6.1

## Goal

Update `sh/gh/bench-report.py`, `bench/kuic.py`, their tests, and benchmark docs to support `swole bench --report` schema v6 (keeping v2-v4 readable during transition, keeping `inconclusive` distinct from `unchanged`, handling `unresolved` `timer_changed` without ratio/bounds and `throughput_changed` with diagnostic bounds, validating `clock_overhead_ns`, and failing closed on unknown verdicts, reasons, schemas, or malformed numbers), then bump the synchronized `flake.lock` + `Cargo.toml` (+ `Cargo.lock`) `swole` pin to the `cargo-swole-v0.6.1` release with x86_64 SwoleSim and real v6 `swole bench` verification.

Non-goals: public API or wire changes; recomputing `short_per_call_window` in `moq`'s readers (`cargo-swole` owns that check); dropping v2-v4 historical artifact readability before retention/publishing confirms none remain.

## Plan

Imported 2026-12-29 from [#14936](https://github.com/moq-dev/moq/issues/14936).

Decided 2026-12-29 (triage, `/quest-import` of [#14936](https://github.com/moq-dev/moq/issues/14936)): ✅ plan `[M]` in `0.23.x` bundling v6 reader support in `sh/gh/bench-report.py` and `bench/kuic.py` with the synchronized `swole` pin bump past `kixel-ai/swole#535` so v6 parsing is verified against a real producer on x86_64 while keeping `0.23.0` focused (rejected: reader-only `[S]` prep verified only against mocks; inline Fix; placing in `0.22.0` or `0`).

Decided 2027-01-01 (maintainer): ✅ move this to `0.22.0` and upgrade now, straight to the `cargo-swole-v0.6.1` release, superseding the milestone pick above. It touches only benchmarks and their tooling, with no public API or wire change, and `moq` otherwise stays on a `0.2.0` pin without the later simulator fixes (rejected: waiting in `0.23.x` until `0.23.0` ships).

### Verified context on `origin/main`

- **Synchronized pin**: `Cargo.toml:235` and `flake.lock:401` pin `swole` at `0cc50d407c662049f350a50a5abe9fd65b2dbdea`, enforced by `sh/swole-pin.py:12-17` (called by `sh/gh/check.txt:3`).
- **Upstream schema v6** ([kixel-ai/swole#535](https://github.com/kixel-ai/swole/pull/535), merged at `728e64ee2d`, after v5 `5b65130ad2` dropped `timers` in `#486`):
  - Adds top-level `clock_overhead_ns` beside `clock_resolution_ns`. `cargo-swole` itself computes `short_per_call_window` from `max(clock_resolution_ns / 0.02, clock_overhead_ns / 0.10)`; `moq`'s readers validate numeric fields when present and do not recompute `short_per_call_window`.
  - Adds distinct `"inconclusive"` verdict (interval crossing ±2%); only `"slower"` and `"faster"` indicate direction.
  - Adds `"unresolved"` with `"reason": "timer_changed"`, emitting `{"verdict": "unresolved", "reason": "timer_changed"}` with **no** `value`/`lower`/`upper`/`unit`.
  - Adds `"unresolved"` with `"reason": "throughput_changed"`, keeping diagnostic `value`/`lower`/`upper`/`unit` bounds (alongside `mixed_window` and `short_per_call_window`).
- **Precedents**: [moq-dev/moq#12604](https://github.com/moq-dev/moq/pull/12604) (`695c1770c5e`, swole PROTOCOL 2 + `bench --report` v4 + synchronized pin bump) and [moq-dev/moq#13142](https://github.com/moq-dev/moq/pull/13142) (`52ddeda1e48`, pairing bases across swole bumps). Note that `rs/Cargo.nix` and `rs/crate-hashes.json` touched by `#12604` no longer exist on `main`.

### Implementation steps

1. **Update `sh/gh/bench-report.py` for v6 while keeping v2-v4 readable**:
   - `sh/gh/bench-report.py:67-81` (`swole_reports`): accept `schema_version` in `(2, 3, 4, 5, 6)` with `mode == "bench"`, failing closed on any other schema version or mode. Validate top-level `clock_overhead_ns` (and `clock_resolution_ns`) when present via finite non-negative non-bool checks (rejecting `bool`, non-numbers, `NaN`, `inf`, or negative values rather than silently treating them as `0`).
   - `sh/gh/bench-report.py:113-122` (`THRESHOLD_PCT = 10`, `verdict()`): keep `"inconclusive"` distinct from `"unchanged"` when classifying comparable non-`unresolved` intervals against Weekly's ±10% bar: classify `lower > 1 + THRESHOLD_PCT / 100` as `"regression"`, `upper < 1 - THRESHOLD_PCT / 100` as `"faster"`, intervals wholly inside ±10% (`lower >= 1 - THRESHOLD_PCT / 100 and upper <= 1 + THRESHOLD_PCT / 100`) as `"unchanged"`, and intervals crossing ±10% (neither wholly inside nor wholly past ±10%) as `"inconclusive"` (whereas `bench/kuic.py` preserves swole's ±2% verdict directly). Keep `gate()` (`:199-221`) failing only on `"regression"` or `"unpaired"` (never on `"inconclusive"` or `"unresolved"`).
   - `sh/gh/bench-report.py:138-193` (`paired()`, especially `:174-191`): check `raw_change.get("verdict")` **before** reading `value`/`lower`/`upper`. Fail closed on unknown verdicts (allowlist `{"unchanged", "inconclusive", "slower", "faster", "unresolved"}`; allow omitted `"verdict"` only on v2-v3 and require it on v4+) and missing/unknown `unresolved` reasons (`{"mixed_window", "short_per_call_window", "timer_changed", "throughput_changed"}`). For `unresolved` with `reason == "timer_changed"`, allow absent `value`/`lower`/`upper` (omit `case["change"]` rather than fabricating bounds, while rejecting partial bounds or malformed numbers if present). For every other verdict (including `inconclusive` and diagnostic-bound `unresolved` reasons `mixed_window`, `short_per_call_window`, `throughput_changed`), require finite non-negative `value`, `lower`, `upper` with `lower <= upper`.
   - `sh/gh/bench-report.py:624-662` (`paired_table()` and `PAIRED_SECTIONS`): guard the sort key at `:626` (`case.get("change")`) and `unresolved` formatting at `:638-640` so a `timer_changed` case without `"change"` renders `unresolved (timer_changed)` in the change column and `"-"` (or blank) in the 95% interval column instead of raising `KeyError`. Add a distinct `({"inconclusive"}, "Inconclusive", False)` section in `PAIRED_SECTIONS` (`:652-659`) separate from `Unchanged`.
2. **Update `bench/kuic.py` for v6**:
   - `bench/kuic.py:647-662` (`Timed`): make `change: float | None`, `lower: float | None`, and `upper: float | None` optional, update the `verdict` comment to cover `inconclusive` and `unresolved`, and keep `miss` equal to `self.verdict == "slower"` (only `slower` fails; `inconclusive` and `unresolved` never fail).
   - `bench/kuic.py:679-700` (`timed()`): validate `schema_version` in `(2, 3, 4, 5, 6)` (and `mode == "bench"` when present, updating minimal unit-test dicts in `bench/kuic.test.py:274-298` if required) and validate `clock_overhead_ns` / `clock_resolution_ns` when present (reject `bool`, non-number, `NaN`, `inf`, negative). Accept `"inconclusive"` in the verdict allowlist (`{"unchanged", "inconclusive", "slower", "faster", "unresolved"}`) and fail closed with `Refused` on unknown verdicts, missing/unknown `unresolved` reasons, or invalid bounds (`lower > upper`, malformed/partial numbers). Check `change["verdict"]` before reading `value`/`lower`/`upper`, allowing `None` bounds only for `unresolved`/`timer_changed` and requiring valid finite bounds otherwise. Default missing `windows` to `{}` instead of `[]` (`:697`).
   - `bench/kuic.py:855-872` (`markdown()`): render `"-"` for the `change` and `95% interval` columns when `t.change is None` (or `t.lower is None` / `t.upper is None`).
3. **Update docs and fixture tests**:
   - Update `bench/weekly/README.md:122-130` (at `:127`) to document `inconclusive`, the `unresolved` reasons (`mixed_window`, `short_per_call_window` with `clock_overhead_ns`, `timer_changed` without ratio/interval, `throughput_changed` with diagnostic bounds), and that only `slower`/`faster` indicate direction. Check `bench/kuic/README.md:74-78` for consistency.
   - Expand `sh/gh/bench-report.test.py:297-475` (updating `:351` where schema `5` was rejected to reject invalid schemas like `1` and `7`, and updating `paired_reports()` / `test_paired_reports_classify_by_interval_and_gate_regressions` / `test_paired_comparison_publishes_beside_the_trend` so the crossing-±10% `lock[1]` row asserts `inconclusive` beside an inside-±10% `unchanged` row) with fixtures for: v2-v4 compat, v6 `inconclusive`, `timer_changed` (no bounds, rendered cleanly in `paired_section`), `throughput_changed` (diagnostic bounds), `short_per_call_window` with `clock_overhead_ns`, mixed v2-v4 + v6 runs through `prepare`/`record`/`index`/`gate`, unknown verdicts/reasons/schemas, and malformed numbers (NaN/inf/negative/bool/`lower > upper`/partial bounds).
   - Expand `bench/kuic.test.py:244-298` with fixtures for v6 `inconclusive`, `timer_changed` (no bounds, rendered as `"-"` in `markdown()`), `throughput_changed` (with bounds), `short_per_call_window` with `clock_overhead_ns`, unknown verdicts/reasons/schemas, and malformed numbers.
4. **Bump synchronized `swole` pin and audit upstream breaking changes (`0cc50d40..cargo-swole-v0.6.1`)**:
   - Bump `swole` together in `flake.lock` (`:401`) and `Cargo.toml` + `Cargo.lock` to `cargo-swole-v0.6.1` (`a13da59cec92e62838ba4a423fc450dacda48017`), verified by `python3 sh/swole-pin.py`.
   - Audit upstream breaking harness, SwoleSim, and CLI changes across `0cc50d40..cargo-swole-v0.6.1`, reading the release changelogs for anything after `#535` beyond this list (such as `inspect --json` schema v3), and adapt any affected workspace benches (`rs/*/benches/`) or scripts (`sh/rs/instructions.sh`, `sh/gh/nightly.sh`, `bench/swole.sh`, `bench/kuic.py`):
     - `#463` (CLI benchmark filtering, Cargo build pruning, missing harness diagnostics)
     - `#464` (per-call input preparation & explicit self-timed verification)
     - `#465` (`swole::Counter` typed units & sample peaks) and `#531` (splitting `Peak` from `Counter` & validating counter consistency)
     - `#532` (rejecting unpolled futures & invalid throughput declarations)
     - `#467` (counting only the benchmark body under SwoleSim; may shift instruction baselines)
     - `#486` (timing windows as sole timer declaration, v5 dropping `timers`)
     - `#487` (timing bare and `Copy` benchmarks without buffering inputs)
     - `#492` (CLI dropping `--cross` and `--time-warp`)
     - `#497` (`sim` table units & doctor checks) and `#500` (SwoleSim refusal diagnostics)
     - `#521` (freezing kernel emulation at the Rust benchmark boundary)
     - `#533` (rejecting constant-folded benchmark bodies in `sim`)
     - `#534` (`sim` report schema v4; verify `bench/kuic.py:rows()` and `sh/rs/instructions.sh` remain compatible)
     - `#535` (`bench` report schema v6)
5. **Validate on x86_64**:
   - Run `python3 sh/swole-pin.py` and `just gh test` (covering `sh/gh/bench-report.test.py` and `bench/kuic.test.py`).
   - Run a real paired v6 `swole bench --report` on x86_64 and verify it alongside a retained v2-v4 fixture through `just gh benchmark-report rust`, `prepare`, `record`, `index`, and `gate`.
   - Run `just rs instructions run` (and `bench/kuic.py count` on a target) on x86_64 to verify SwoleSim compatibility after the pin bump, plus `just ci`.

Public API: none. Wire: none.

## Hosts

- x86_64 - SwoleSim instruction counts and real v6 swole bench verification require x86_64

## Closes

- [#14936](https://github.com/moq-dev/moq/issues/14936)
