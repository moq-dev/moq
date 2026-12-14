# [S] Share json-properties regression fixtures and failure export across Rust and JS

## Goal

Add shared multi-step property-regression corpora (`vectors/json/snapshot-regressions.json` and `vectors/json/window-regressions.json`) replayed by both Rust `moq-json` and JS `@moq/json`, and have both languages' `json-properties` suites emit a drop-in JSON fixture entry when randomized testing finds a failure, while keeping independent `proptest` and `fast-check` searches.

Non-goals: replacing static single-step codec vectors (`vectors.json`, `window-vectors.json`), unifying `proptest` and `fast-check` PRNGs across Rust and JS, or changing public APIs or wire formats.

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan`):

- ✅ Add shared replay files for snapshot and window property regressions alongside drop-in JSON failure emission (rejected: printing JSON on failure with no replay loader).
- ✅ Create top-level `vectors/` now (`vectors/json/snapshot-regressions.json`, `vectors/json/window-regressions.json`) and wire `vectors/` into `sh/dispatch.sh` (rejected: placing fixtures under `rs/moq-json/tests/` until `vectors-and-test-layout.md` moves them).

Steps:

1. **Wire `vectors/` into CI selection** (if not already present from [shared-resume-model-fixtures](/quest/0.22.0/shared-resume-model-fixtures.md) or [vectors-and-test-layout](/quest/0.22.0/repo-layout/vectors-and-test-layout.md)):
   - Add `vectors/` to `module rs` and `module js` in `sh/dispatch.sh`.
   - Confirm `sh/rs/reads.sh` and `sh/js/workspace.py` detect the relative cross-tree reads into `vectors/json/*-regressions.json` and cover the selection in `sh/rs/select.test.py`.
2. **Define shared schemas backed directly by the runtime step types**:
   - Snapshot property regressions (`vectors/json/snapshot-regressions.json`): `{ name, note?, deltas: bool, steps: [{ value, reset, restate }] }` matching `rs/moq-json/src/snapshot/encoder.rs` and `js/json/src/snapshot/properties.test.ts`.
   - Window property regressions (`vectors/json/window-regressions.json`): `{ name, note?, config: { ops: bool, checkpointRecords?: number }, steps: [{ edit: { push } | { pop } | "restate", reset, drop }], join: number }` matching Rust's `#[serde(rename_all = "lowercase")]` `Edit` enum (`Push(Value) | Pop(u64) | Restate`, with `#[serde(skip_serializing_if = "Option::is_none")]` on `checkpointRecords`) and updating JS's internal test `Step.edit` in `js/json/src/window/properties.test.ts` from `{ restate: true }` to `"restate"` so both languages serialize identically without a custom adapter.
   - Seed each file with at least one small smoke case (covering reset, restate, and special keys such as `__proto__` and `null`) so the replay loaders, serializers, and cross-tree CI selection stay exercised.
3. **Add shared replay tests and drop-in failure export**:
   - In Rust (`rs/moq-json/src/snapshot/encoder.rs`, `rs/moq-json/src/window/properties.rs`) and JS (`js/json/src/snapshot/properties.test.ts`, `js/json/src/window/properties.test.ts`), add deterministic tests replaying every entry in `vectors/json/snapshot-regressions.json` and `vectors/json/window-regressions.json`.
   - On `proptest` / `fast-check` failure (after shrinking), print the minimized failing sequence serialized in the exact corpus entry JSON shape so graduating a nightly failure is a direct paste into the matching file.
   - Clarify the header comment in `test/json-properties.sh` that `MOQ_JSON_SEED` replays each runner's own PRNG independently while `vectors/json/*-regressions.json` replays identical histories across both.
4. **Verify**:
   - Confirm a broken fixture fails both Rust and JS replay tests and that printed failure JSON round-trips cleanly through both loaders.
   - Run `just ci`.

Public API: none. Wire: none.

## Related

- [Share minimized resume_model failure histories across Rust and JS](/quest/0.22.0/shared-resume-model-fixtures.md) - sibling shared failure-history corpus for `moq-net` and `@moq/net`
- [Centralize shared vectors/, fix moq-interop paths, and group test/](/quest/0.22.0/repo-layout/vectors-and-test-layout.md) - moves remaining cross-language fixtures into `vectors/`
