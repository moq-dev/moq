# [M] Fix api-diff failures on moq-net, moq-tokio, and @moq/net

## Goal

`just api-diff --deny` (Nightly's `api-diff / Public API` job and `release`'s API gate) passes on `main` while `version.json` has `phase == "additive"`: genuine additive-phase breaks on `moq-net` and `moq-tokio` are restored compatibly, and false positives in `sh/api-diff/` (for moved/re-exported Rust types and additive JS optional constructor parameters) are fixed with regression tests.

## Plan

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, `api-diff / Public API`), failing three surfaces:

1. **`moq-net` (`0.22.2 -> 0.22.0`, 7 major checks failed):**
   - `enum_variant_added`: `ClaimShape::Rooted` and `ClaimShape::RootedCovered` added to an exhaustive public enum in `rs/moq-net/src/lite/subscriber/routed/bench.rs` (culprit: [moq-dev/moq#11322](https://github.com/moq-dev/moq/pull/11322)).
   - `function_missing`: `moq_net::fuzz::evict` removed (culprit: [moq-dev/moq#11427](https://github.com/moq-dev/moq/pull/11427)).
   - `enum_missing` / `function_missing` / `module_missing` / `struct_missing` / `trait_missing` / `pub_module_level_const_missing` on `moq_net::transport::*`, `moq_net::path::*`, and `moq_net::InvalidPrefix` (verify whether these were actually removed or moved/re-exported across crates in a way `sh/api-diff/run.sh`'s rustdoc-JSON `cargo-semver-checks` invocation mishandles).
2. **`moq-tokio` (`0.22.2 -> 0.22.0`, 3 major checks failed):** `enum_missing`, `function_missing`, `struct_missing` — inspect the full `just api-diff rust` output against `0.22.2`.
3. **`@moq/net` (`0.22.1`, JS `breaks.awk`):**
   - `Origin.Producer` changed `constructor();` to `constructor(options?: Origin.ProducerOptions);`. `sh/api-diff/breaks.awk` documents that appending optional parameters to a constructor reads as unchanged, yet flagged `@moq/net` as `break` — inspect `pair_extensions()` in `sh/api-diff/breaks.awk` and the full `@moq/net` diff to fix the bug (and verify whether any other line in `@moq/net`'s diff is a real break).

Steps:
- Run `just api-diff --deny` locally to reproduce every reported break across `rust`, `js`, and `ffi`.
- Distinguish genuine additive-phase API breaks (which must be made additive per `AGENTS.md` while `version.json` `phase == "additive"`, e.g. restoring public re-exports, keeping `fuzz::evict` or verifying private-feature isolation, and handling `ClaimShape` compatibly) from checker bugs (`cargo-semver-checks` handling of moved/re-exported types, `sh/api-diff/breaks.awk` optional constructor parameter matching).
- Fix any genuine additive breaks and fix the checker bugs with unit tests in `sh/api-diff/`, confirming `just api-diff --deny` passes cleanly. If any break is intentionally breaking and requires a maintainer decision on reverting vs gating behind a feature or `0.23`, surface it under PR `## Waiting`.

Public API: restores additive `0.22.x` compatibility on `moq-net` / `moq-tokio` where broken. Wire: none.

## Related

- [Run diff-scoped api-diff in main's merge queue during additive phase](/quest/0.22.0/queue-api-diff.md) - [PR #11336](https://github.com/moq-dev/moq/pull/11336) moves `api-diff` into `main`'s merge queue so new additive breaks cannot land
