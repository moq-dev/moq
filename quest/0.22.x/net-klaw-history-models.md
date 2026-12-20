# [S] Check moq-net bounded histories once per candidate with klaw::History

## Goal

Adopt `klaw`'s serial `History` API across all five bounded-history model suites in `rs/moq-net` (`spans_model`, `gaps_model`, `lite/accounting_model`, `lite/publisher/accounting_model`, and `tests/integration/publisher_accounting`) so each accepted candidate replays once instead of replaying in both `step` and `invariant` or hashing event lists in the visited set, preserving exact accepted-prefix and shortest-witness parity while leaving `lite/bounds_tests.rs` on `Machine`.

## Plan

Upstream `kla` moved to [kixel-ai/klaw](https://github.com/kixel-ai/klaw), and the serial `History` API merged in [kixel-ai/klaw#15](https://github.com/kixel-ai/klaw/pull/15) (published in `klaw 0.6.0`).

1. Once [migrate-kla-to-klaw](/quest/0.22.x/migrate-kla-to-klaw.md) moves the workspace dev-dependency to `klaw 0.6.0`, pilot `klaw::History` on `rs/moq-net/src/model/gaps_model.rs` and `rs/moq-net/src/model/spans_model.rs` first (both currently replay twice per candidate, in `step` and `invariant`):
   - Preserve exact production calls, event order, refusals, depths, early deadlock failures, and shortest witness replays.
   - Verify exact accepted-prefix equality against the existing models (including the empty history), on timed and scale-less tracks for `spans_model`, and keep its refused-overlap regression checks (`overlapping_calls_are_refused`, `scale_less_overlapping_calls_are_refused`).
   - Record before/after replay calls, runtime, and peak memory on identical inputs.
2. In `rs/moq-net/src/lite/accounting_model.rs`, use `find` to prove the model reaches `Open -> Abort -> Update(Narrow)` at depth 3 and verify removing the relevant update eliminates the witness.
3. Port `lite/accounting_model.rs`, `lite/publisher/accounting_model.rs`, and `tests/integration/publisher_accounting.rs` with the same parity checks (preserving peer variants, history-dependent IDs, explicit longer tests, and known-divergence handling). Keep `rs/moq-net/src/lite/bounds_tests.rs` on the state-graph `Machine`.

Public API: none. Wire: none.

## Required

- [Migrate workspace model-checker dependency from kla to klaw 0.6.0](/quest/0.22.x/migrate-kla-to-klaw.md) - moves the workspace dev-dependency from `kla 0.4.0` to `klaw 0.6.0` before adopting `klaw::History`

## Closes

- [#11390](https://github.com/moq-dev/moq/issues/11390)

## Related

- [Prove non-core media, JSON, and gateway invariants with kla](/quest/0.22.x/kla-non-core/README.md) - non-core media/mux suites waiting on `History` adoption here
