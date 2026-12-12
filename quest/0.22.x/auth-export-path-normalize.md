# [XS] Export path::normalize from moq-auth and @moq/auth

## Goal

`moq-auth` exports `moq_auth::path::normalize` (via `pub mod path` exposing `normalize` only) and `@moq/auth` mirrors the export so hosts rewriting third-party grant roots normalize slashes and escaped `\/` segments with the exact same rules as `moq-auth`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ export `moq_auth::path::normalize` (`pub mod path` exposing `normalize` only) and mirror it in `@moq/auth` (rejected: adding a `Grant::normalize_root` method; keeping root normalization private).

- `rs/moq-auth/src/lib.rs` and `rs/moq-auth/src/path.rs`: narrow `validate`, `signable`, and `strip_prefix` from `pub fn` to `pub(crate) fn`, then change `mod path;` to `pub mod path;` so only `moq_auth::path::normalize` is public. Document that `normalize` trims leading/trailing unescaped `/` and collapses consecutive unescaped `/` (preserving escaped `\/`) while leaving full path validation to `Grant::validate` / `moq_net::Path::new`.
- `js/auth/src/path.ts` and `js/auth/src/index.ts`: expose a `path` namespace containing only `normalize` (by pointing `export * as path` at a dedicated module that re-exports only `normalize`, rather than wildcard-exporting `./path.ts` which also exports `validate`, `signable`, and `stripPrefix` at runtime despite `@internal`), per `AGENTS.md` Cross-Package Sync.
- Add shared parity test cases in Rust and JS covering empty paths, leading/trailing/repeated `/`, and escaped `\/`, and update API snapshots (`phase = "additive"`, purely additive).

Public API: additive (`moq_auth::path::normalize` and `@moq/auth` mirror). Wire: none.

## Closes

- [#11405](https://github.com/moq-dev/moq/issues/11405)
