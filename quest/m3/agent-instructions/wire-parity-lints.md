# [S] Expand Rust/JS wire-field parity lints across moq-auth (Claims, Grant) and hang catalog

## Goal

Extend `sh/parity.py`'s Rust/JS wire JSON field-parity check beyond `moq-auth::Scope` to `moq-auth` (`Claims`, `Grant`) and `hang` catalog wire structs/schemas, turning cross-language wire drift into a fast lint failure during `just rs lint` and the JS workspace check (both run `sh/parity.py`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Expand wire-field parity linting to `moq-auth` (`Claims`, `Grant`) and `hang` catalog schemas in addition to `moq-auth::Scope` (rejected: stopping at `Scope` only).

Implementation guidance:

- Build on the `Scope` parity helper in `sh/parity.py` + `sh/parity.test.py` (cargo-free, so the JS check runs it too):
  - Check `rs/moq-auth/src/wire.rs` `Claims` and `Grant` (plus `Publish`/`Access` wire structs) against `js/auth/src/claims.ts`, `js/auth/src/contract.ts`, and `js/auth/src/wire.ts` (respecting `#[serde(rename = "...")]` names like `exp`/`iat`/`nbf`/`jti`).
  - Check `rs/hang/src/catalog/` wire definitions against `js/hang/src/catalog/` Zod schemas so adding a catalog field on one side fails `just check` until both sides match: derive the Rust root wire keys from the serialized `Wire` struct fields in `rs/hang/src/catalog/root.rs` (excluding `#[serde(flatten)]` / `#[serde(skip)]`) plus the separately parsed `version` in `rs/hang/src/catalog/skipped.rs`, verify both that `RESERVED` in `rs/hang/src/catalog/root.rs` matches that set and that the JS root schema matches it (excluding application extensions such as `mpegts`), and compare section wire structs (`Video`, `Audio`, `Track`, etc.) directly against their JS Zod schemas.
- Add synthetic drift unit tests in `sh/parity.test.py` proving missing/extra fields on either side fail fast.

Public API: none. Wire: none.

