# [S] Expand Rust/JS wire-field parity checks across moq-auth (Claims, Grant) and hang catalog

## Goal

Extend the `fields` section of `rs/moq-auth/tests/corpus.json` beyond `scope` to the `moq-auth` `Claims` and `Grant` wire structs, and give `hang`'s catalog the same check through its shared fixtures, so adding or renaming a wire field on one side fails both languages' tests until the other side and the list match.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Expand wire-field parity checking to `moq-auth` (`Claims`, `Grant`) and `hang` catalog schemas in addition to `moq-auth::Scope` (rejected: stopping at `Scope` only).

Decided 2026-12-06 (maintainer, on [moq-dev/moq#10780](https://github.com/moq-dev/moq/pull/10780)):

- ✅ Check parity against a field list in the shared corpus that both languages already replay, read from each side's own schema (rejected: a hand-written Rust/TS lexer such as the deleted `sh/parity.py`).

Implementation guidance:

- Build on the `Scope` check: `rs/moq-auth/src/corpus.rs` (`scope_fields`) captures the names serde's derive passes to `deserialize_struct` for `wire::Scope`, and `js/auth/src/corpus.test.ts` (`fields`) reads the keys of the `z.strictObject` `ScopeWireSchema` in `js/auth/src/claims.ts`. Both compare them, sorted, with `corpus.json`'s `fields.scope`.
  - Add `fields.claims` and `fields.grant` (plus `publish`/`access` if they are separate wire objects) for `rs/moq-auth/src/wire.rs` `Claims` and `Grant`, against `js/auth/src/claims.ts`, `js/auth/src/contract.ts`, and `js/auth/src/wire.ts`. Serde reports renamed names (`exp`, `iat`, `nbf`, `jti`), so the capture needs no rename handling. A struct with `#[serde(flatten)]` deserializes through `deserialize_map` and reports no field list, so give it its own capture or check the flattened parts separately.
  - Hoist each JS object literal the check reads into a module-private or `@internal` const, as `ScopeWireSchema` is, rather than walking a `z.pipe`.
  - Check `rs/hang/src/catalog/` wire definitions against `js/hang/src/catalog/` Zod schemas, using a field list in a fixture both sides already replay (such as `rs/hang/fixtures/catalog-parity.json`). The Rust root keys are the serialized `Wire` struct fields in `rs/hang/src/catalog/root.rs` (excluding `#[serde(flatten)]` / `#[serde(skip)]`) plus `version`, parsed separately in `rs/hang/src/catalog/skipped.rs`. Also check that `RESERVED` in `root.rs` matches that set and that the JS root schema matches it (excluding application extensions such as `mpegts`). Compare the section wire structs (`Video`, `Audio`, `Track`, etc.) directly against their JS Zod schemas.
- Prove each new entry once by renaming a field on each side and watching that side's test fail.

Public API: none. Wire: none.
