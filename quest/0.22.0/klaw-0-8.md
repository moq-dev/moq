# [S] Upgrade to klaw 0.8.0 and adopt new 0.8 features

## Goal

Upgrade the workspace dev-dependency `klaw` from `0.7.0` to `0.8.0` across all 14 workspace crates, adapt the two `Violation::rule` `Cow<'static, str>` comparisons, replace the threaded-history witness workaround in `moq-net`'s accounting model with `.cover()`, and evaluate `Checker::audit_merges()` on the four `.quotient()`/`.canonical()` models, keeping only those whose audit earns its runtime.

Non-goals: public API or wire changes (`klaw` is dev-only; workspace MSRV is already `1.96` with `rust-toolchain.toml` at `1.98.1`), splitting the bump per crate, or adopting speculative 0.8 APIs where no model benefits.

## Plan

Imported 2026-12-27 from [#14641](https://github.com/moq-dev/moq/issues/14641).

Decided 2026-12-27 (triage, `/quest-import` of [#14641](https://github.com/moq-dev/moq/issues/14641)): ✅ plan `[S]` in `0.22.0` to bump workspace `klaw` to `0.8.0`, fix the two `Cow<'static, str>` comparisons, replace the threaded-history witness workaround with `.cover()`, and evaluate `Checker::audit_merges()` on the four reduced-graph models keeping only those that earn their runtime (rejected: bare version bump without adopting `.cover()` / evaluating `audit_merges()`; splitting per crate).

Verified locations on `origin/main`:

- `Cargo.toml:120`: workspace pin `klaw = "0.7.0"` shared by 14 crates (`rs/{moq-archive,kixel-net,kuic,moq-json,moq-uring,moq-hls,moq-audio,moq-mux,moq-tokio,moq-net,moq-relay,moq-webrtc,moq-video,test-env}/Cargo.toml`); no occurrences of removed `history::Threaded` exist in the workspace.
- `Violation::rule` tuple comparisons needing `.as_ref()` (2 sites):
  - `rs/test-env/src/schedule/test.rs:55-58` (`(violation.rule, &violation.trace()[..])`)
  - `rs/moq-net/src/session/tests/idle_model.rs:546-549` (`(broken.rule, &broken.trace()[..])`)
- Threaded `Histories` `.cover()` adoption (1 site):
  - `rs/moq-net/src/lite/accounting_model.rs:289-301` (`the_reader_gets_every_start`): currently uses a manual single-witness replay because `0.7.0` threaded histories did not support `.cover()`.
- `.quotient()` / `.canonical()` models to evaluate with `Checker::audit_merges()` (4 sites):
  - `rs/moq-net/src/model/listing/lifecycle_model.rs:161-165` (`churn_cannot_starve_a_synced_mark`, `.quotient(...)` + `.audit_limit(1_000)`)
  - `rs/kuic/src/connection/streams/lease/model.rs:797-799` (`three`, `#[ignore]` full graph, `.quotient(...)` + `.audit_limit(20_000)`)
  - `rs/moq-net/src/model/resume/test/stale_model.rs:877,917` (`.canonical(key)`)
  - `rs/moq-net/src/model/resume/test/reader_model.rs:984` (`.fingerprint().canonical(...)`)

### Implementation steps

1. **Bump workspace pin and migrate to `klaw 0.8.0`**:
   - Update `klaw = "0.8.0"` in root `Cargo.toml` and refresh `Cargo.lock`.
   - Fix the two `Violation::rule` `Cow<'static, str>` comparisons in `rs/test-env/src/schedule/test.rs:55-58` and `rs/moq-net/src/session/tests/idle_model.rs:546-549` (match `violation.rule.as_ref()` / `broken.rule.as_ref()`), plus any non-`Sync` `.cover*()` closure captures surfaced by compilation across all 14 crates.
2. **Adopt threaded `.cover()` in `accounting_model.rs`**:
   - In `rs/moq-net/src/lite/accounting_model.rs:289-301` (`the_reader_gets_every_start`), replace the manual `witness` replay workaround with a `.cover(...)` goal directly on the `.threads(...)` `klaw::history` search, proving the search itself reaches `observation.narrowed_after_abort`.
3. **Evaluate `Checker::audit_merges()` on the 4 `.quotient()`/`.canonical()` models**:
   - Test adding `.audit_merges()` to each of the four models (`lifecycle_model.rs:164`, `lease/model.rs:797`, `stale_model.rs:877` (leave the mutant loop at `:917` fast unless useful), and `reader_model.rs:984`).
   - Measure runtime impact and verify whether any merge-audit failure surfaces a real bug in a quotient/canonical key (fix if so).
   - Keep `.audit_merges()` only on models where it passes cleanly and earns its wall-clock cost in normal test runs (or in ignored full-graph suites like `lease/model.rs:797`), recording the measured timing and keep/drop rationale for each of the four in PR `## Validation`.
4. **Validation**:
   - Compile and run all model tests across all 14 workspace crates that depend on `klaw` (including `just rs fast` for affected crates and the relevant model tests, plus `just check`).

Public API: none (`klaw` is a dev-dependency). Wire: none.

## Closes

- [#14641](https://github.com/moq-dev/moq/issues/14641)
