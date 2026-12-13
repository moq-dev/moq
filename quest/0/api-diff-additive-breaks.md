# [M] Fix api-diff failures on moq-net, moq-tokio, and @moq/net

## Goal

`just api-diff --deny` (Nightly's `api-diff / Public API` job and `release`'s API gate) passes on `main` while `version.json` has `phase == "additive"`: genuine additive-phase breaks on `moq-net`, `moq-tokio`, and `@moq/net` are restored compatibly, and any independently reproduced false positives in `sh/api-diff/` are fixed with regression tests.

## Plan

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, `api-diff / Public API`), failing three surfaces:

1. **`moq-net` (`0.22.2 -> 0.22.0`, 7 major checks failed):**
   - `enum_variant_added`: `ClaimShape::Rooted` and `ClaimShape::RootedCovered` added to an exhaustive public enum in `rs/moq-net/src/lite/subscriber/routed/bench.rs` (culprit: [moq-dev/moq#11322](https://github.com/moq-dev/moq/pull/11322)).
   - `function_missing`: `moq_net::fuzz::evict` removed (culprit: [moq-dev/moq#11427](https://github.com/moq-dev/moq/pull/11427)).
   - `enum_missing` / `function_missing` / `module_missing` / `struct_missing` / `trait_missing` / `pub_module_level_const_missing` on `moq_net::transport::*`, `moq_net::path::*`, and `moq_net::InvalidPrefix` (verify whether these were actually removed or moved/re-exported across crates in a way `sh/api-diff/run.sh`'s rustdoc-JSON `cargo-semver-checks` invocation mishandles).
2. **`moq-tokio` (`0.22.2 -> 0.22.0`, 3 major checks failed):** `enum_missing`, `function_missing`, `struct_missing`; inspect the full `just api-diff rust` output against `0.22.2`.
3. **`@moq/net` (`0.22.1`, genuine interface break):**
   - `Connection.Session` (`js/net/api/index.api.md:236`) added a required `consumeBroadcast(path: Path.Valid | string): Broadcast.Consumer;` method absent from the released `0.22.1` interface, so existing implementations stop satisfying `Connection.Session` (`sh/api-diff/breaks.awk:79-89` correctly flags this as breaking; `Origin.Producer`'s optional constructor parameter already passes `sh/api-diff/breaks.test.sh:239-247`). Make the `@moq/net` addition additive (for example an optional method, a standalone helper, or class-only method without adding a required member to the released interface).

Steps:
- Run `just api-diff --deny` locally to reproduce every reported break across `rust`, `js`, and `ffi`.
- Restore additive `0.22.x` compatibility on `moq-net`, `moq-tokio`, and `@moq/net` (per `AGENTS.md` while `version.json` `phase == "additive"`). Change `sh/api-diff/` only for independently reproduced checker false positives (such as moved/re-exported Rust types if `cargo-semver-checks` mishandles them), adding regression tests for any checker fix.
- Confirm `just api-diff --deny` passes cleanly. If any break is intentionally breaking and requires a maintainer decision on reverting vs gating behind a feature or `0.23`, surface it under PR `## Waiting`.

Public API: restores additive `0.22.x` compatibility on `moq-net`, `moq-tokio`, and `@moq/net`. Wire: none.

## Related

- [Run diff-scoped api-diff in main's merge queue during additive phase](/quest/0.22.0/queue-api-diff.md) - [PR #11336](https://github.com/moq-dev/moq/pull/11336) moves `api-diff` into `main`'s merge queue so new additive breaks cannot land
