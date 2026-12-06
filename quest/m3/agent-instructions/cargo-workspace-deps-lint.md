# [S] Enforce Cargo { workspace = true } in sh/rs/arch.py and clean up existing manifest drift

## Goal

Mechanically enforce that every workspace member manifest uses `{ workspace = true }` for dependencies declared in root `[workspace.dependencies]` (replacing the unenforced prose rule in `quest context rust`), and migrate the 34 existing drifting entries.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Convert `{ workspace = true }` into a check in `sh/rs/arch.py` and fix the existing drift across workspace manifests (rejected: keeping it as prose only).

Implementation guidance:

- Extend `sh/rs/arch.py` + `sh/rs/arch.test.py` to scan every workspace member `Cargo.toml` (excluding `workspace-hack` and `*-fuzz`, plus narrow documented exceptions such as `uniffi-bindgen`'s git-patched `uniffi` and path-only internal dev-dependencies for publishing) and fail whenever a dependency present in root `[workspace.dependencies]` omits `workspace = true`.
- Migrate the existing drifting entries (currently 34 across `kio`, `moq-tokio`, `kuic`, `kuic-sock`, `moq-relay`, `moq-uring`, `moq-webrtc`), keeping feature sets and `default-features` semantics identical.
- Run `just rs cargo-nix`, `cargo hakari generate`, and `just check` to keep `nix/Cargo.nix` and `Cargo.lock` clean.

Public API: none. Wire: none.

## Required

- [Prune dead agent prose and add executable arch, unsafe, sideEffects, and auth Scope parity lints](/quest/m3/agent-instructions/prune-and-arch-lints.md) - introduces `sh/rs/arch.py`
