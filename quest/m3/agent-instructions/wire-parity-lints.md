# [S] Expand Rust/JS wire-field parity lints across moq-auth (Claims, Grant) and hang catalog

## Goal

Extend `sh/rs/arch.py`'s Rust/JS wire JSON field-parity check beyond `moq-auth::Scope` to `moq-auth` (`Claims`, `Grant`) and `hang` catalog wire structs/schemas, turning cross-language wire drift into a fast lint failure during `just rs lint`.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Expand wire-field parity linting to `moq-auth` (`Claims`, `Grant`) and `hang` catalog schemas in addition to `moq-auth::Scope` (rejected: stopping at `Scope` only).

Implementation guidance:

- Build on the `Scope` parity helper in `sh/rs/arch.py` + `sh/rs/arch.test.py`:
  - Check `rs/moq-auth/src/wire.rs` `Claims` and `Grant` (plus `Publish`/`Access` wire structs) against `js/auth/src/claims.ts`, `js/auth/src/contract.ts`, and `js/auth/src/wire.ts` (respecting `#[serde(rename = "...")]` names like `exp`/`iat`/`nbf`/`jti`).
  - Check `rs/hang/src/catalog/` wire structs (`Root`, `Video`, `Audio`, `Track`, etc.) against `js/hang/src/catalog/` Zod schemas so adding a catalog field on one side fails `just check` until both sides match.
- Add synthetic drift unit tests in `sh/rs/arch.test.py` proving missing/extra fields on either side fail fast.

Public API: none. Wire: none.

## Required

- [Prune dead agent prose and add executable arch, unsafe, sideEffects, and auth Scope parity lints](/quest/m3/agent-instructions/prune-and-arch-lints.md) - introduces the `sh/rs/arch.py` wire parity helper
