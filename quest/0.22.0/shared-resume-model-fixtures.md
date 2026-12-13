# [M] Share minimized resume_model failure histories across Rust and JS

## Goal

Replay one shared JSON corpus of minimized `resume_model` failure histories (`vectors/resume-model/regressions.json`) in both Rust `moq-net` and JS `@moq/net` (deleting the duplicated per-language regression lists in `rs/moq-net/src/model/resume_model.rs` and `js/net/src/resume.model.test.ts`), and have both runners emit a drop-in JSON fixture entry on randomized property-test failure while keeping independent `proptest` and `fast-check` searches.

Non-goals: unifying `proptest` and `fast-check` PRNGs across Rust and JS, building a general cross-suite trace DSL, or changing public APIs or wire formats.

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan`):

- ✅ Replay one shared JSON corpus across Rust and JS and emit drop-in JSON on failure (rejected: dropping; omitting `json-properties` follow-up).
- ✅ Create top-level `vectors/` now (`vectors/resume-model/regressions.json`) and wire `vectors/` into `sh/dispatch.sh` (rejected: placing fixtures under `rs/moq-net/tests/` until `vectors-and-test-layout.md` moves them).
- ✅ Fix small latent cross-language failures uncovered by unifying all inline Rust and JS cases in the same PR; for deep bugs, allow a temporary per-case `skip` (`rust` or `js`) naming a follow-up fix quest in `quest/0.22.0/`, failing loudly if a skipped case passes (rejected: blocking the PR until every deep latent bug is fixed).

Steps:

1. **Wire `vectors/` into CI selection** (if not already present from [shared-json-property-fixtures](/quest/0.22.0/shared-json-property-fixtures.md) or [vectors-and-test-layout](/quest/0.22.0/repo-layout/vectors-and-test-layout.md)):
   - Add `vectors/` to `module rs` and `module js` in `sh/dispatch.sh`.
   - Confirm `sh/rs/reads.sh` and `sh/js/workspace.py` detect the relative cross-tree reads into `vectors/resume-model/regressions.json` and cover the selection in `sh/rs/select.test.py`.
2. **Share one JSON schema backed directly by the runtime types** (no translation layer between runtime `Case`, printed failure output, and committed fixture):
   - Derive `serde::Serialize` and `serde::Deserialize` on `Case`, `Op`, `Spec`, and `Budget` in `rs/moq-net/src/model/resume_model.rs` matching JS's existing tagged-union shape (`kind` in `"up" | "down" | "write" | "giveUp" | "close" | "end" | "advance" | "expire" | "join" | "leave" | "ranges" | "bounds" | "read"`, `budget` in `"hour" | "short"`, optional `range: [start, end]`, `finish: bool`, optional `local: bool` with `#[serde(default)]`). Use `#[serde(skip_serializing_if = "Option::is_none")]` on every `Option` field (`Spec.range`, `Op::Write.group`, `Op::Close.group`, `Op::Ranges.range`, `Op::Bounds.range`) so Rust omits absent fields instead of emitting `null` where JS checks `=== undefined`.
   - Add `local: bool` support to Rust's `Model::up` (skipping `track.received()` when `local` is true, matching `js/net/src/resume.model.test.ts`) so JS's `local: true` regressions replay in both languages.
   - Wrap each corpus entry in `vectors/resume-model/regressions.json` as `{ name, note?, case, skip?: [{ target: "rust" | "js", quest: "/quest/..." }] }` (omitting `skip` when empty). When a case is marked skipped for the running target, still run it and fail loudly if it passes so stale skips cannot linger; do not check that `skip.quest` exists on disk from Rust/JS unit tests (CI selection does not watch `quest/` for `rs`/`js` tests).
3. **Deduplicate and migrate existing regressions**:
   - Export both inline regression arrays once through the new serializers, deduplicate by normalized case content (merging mirrored pairs while preserving explanatory notes) into `vectors/resume-model/regressions.json`, and delete the inline regression arrays from both `rs/moq-net/src/model/resume_model.rs` and `js/net/src/resume.model.test.ts`.
4. **Triage cross-language results**:
   - Fix small/local failures uncovered by running previously untested cases on the opposite language in the same PR.
   - For any deep latent bug, file a follow-up quest in `quest/0.22.0/` and attach its `skip` entry on that case.
5. **Emit drop-in JSON on randomized failure**:
   - On `proptest` / `fast-check` failure (after shrinking), print the minimized `Case` serialized in the exact corpus entry JSON shape so graduating a nightly failure is a direct paste into `vectors/resume-model/regressions.json`.
   - Clarify the header comment in `test/resume-model.sh` that `MOQ_RESUME_SEED` replays each runner's own PRNG independently while `vectors/resume-model/regressions.json` replays identical histories across both.
6. **Verify**:
   - Confirm a broken fixture fails both Rust and JS replay tests, a passing `skip` entry fails loudly, and printed failure JSON round-trips cleanly through both loaders.
   - Run `just ci`.

Public API: none. Wire: none.

## Related

- [Share json-properties regression fixtures and failure export across Rust and JS](/quest/0.22.0/shared-json-property-fixtures.md) - sibling shared failure-history corpus for `moq-json` and `@moq/json`
- [Centralize shared vectors/, fix moq-interop paths, and group test/](/quest/0.22.0/repo-layout/vectors-and-test-layout.md) - moves remaining cross-language fixtures into `vectors/`
