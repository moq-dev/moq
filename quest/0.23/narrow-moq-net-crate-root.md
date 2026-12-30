# [S] Narrow public crate roots in moq-net and moq-wire

## Goal

Replace all remaining root glob re-exports (`pub use *;`) in `rs/moq-net/src/lib.rs` and the split `rs/moq-wire*` crates (`moq-wire`, `moq-wire-lite`, `moq-wire-ietf`) with explicit curated export lists (matching `rs/moq-tokio/src/lib.rs`), keeping internal helpers out of crate roots and ensuring `cargo doc --no-deps` renders clean roots with zero `missing_docs` warnings.

Non-goals: narrowing `moq-relay`, `moq-tokio`, or `moq-auth` (owned by [narrow-rust-crate-roots.md](/quest/0.23/narrow-rust-crate-roots.md)), or changing wire protocols.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of [narrow-rust-crate-roots.md](/quest/0.23/narrow-rust-crate-roots.md) so `moq-relay`, `moq-tokio`, and `moq-auth` run immediately while only `moq-net` / `moq-wire*` wait on [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) to settle the final Rattle-backed root exports.

Steps:
- Audit every `pub use *;` and `pub mod` in `rs/moq-net/src/lib.rs` and `rs/moq-wire*/src/lib.rs` after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) lands.
- Replace every root glob re-export with an explicit curated `pub use ...::{...};` list (matching `rs/moq-tokio/src/lib.rs`), leaving internal helpers `pub(crate)` or scoped inside their owning module.
- Audit pure data config structs in `moq-net` / `moq-wire*` for `PartialEq` (and `Eq` where valid) derives.
- Mark the PR title with `!`, record any removed or relocated root re-exports in PR `## Impact` for `MIGRATE.md` assembly at the `0.23` cut, and run `just check` plus `cargo doc --no-deps`.

Public API: breaking in `moq-net` and `moq-wire*` (explicit curated crate roots replacing glob re-exports; additive `PartialEq` derives on pure config structs). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - settles `moq-net` and `moq-wire*`'s final root surface before locking explicit re-export lists

## Related

- [Narrow public crate roots in moq-relay, moq-tokio, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - sibling crate-root narrowing quest running independently ahead of `cutover-rs.md`
