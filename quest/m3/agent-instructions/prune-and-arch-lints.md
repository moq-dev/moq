# [S] Prune dead agent prose and add executable arch, unsafe, sideEffects, and auth Scope parity lints

## Goal

Convert prose-only repository rules into fast executable checks (`sh/rs/arch.py`, `clippy::undocumented_unsafe_blocks` in `rs/kio`, JS `sideEffects` entrypoint leak check in `js/common/deps.ts`, and `moq-auth`/`js/auth` `Scope` wire-field parity), delete dead/restated agent prose, and slim `AGENTS.md`, nested `AGENTS.md`, and `REVIEW.md` to irreducible domain invariants while keeping `Quests: ` and `.claude/skills/quest-*` intact until [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) lands.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Keep the `Quests: ` bootstrap line in root `AGENTS.md` and `.claude/skills/quest-*` stubs until upstream [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) ships (rejected: deleting them now).

Implementation guidance:

- Add `sh/rs/arch.py` + `sh/rs/arch.test.py` (wired into `just rs lint` in `rs/justfile` and `just gh test` in `.github/justfile`) enforcing:
  - QUIC stack boundary (forbid new/deepened `quinn*`, `noq*`, or `web-transport*` deps beyond the existing narrow allowlist).
  - No `[[bin]]` target ending in `-cli`.
  - `kio` / `kio-macros` depend on no `moq-*` or `hang` crate.
  - `moq-relay` depends on no media/payload crate (`hang`, `moq-mux`, `moq-video`, `moq-audio`, `moq-transcode`, `moq-loc`, `moq-msf`).
  - `moq-net` has no normal `tokio*` dependency and no `tokio::` calls in `rs/moq-net/src/`.
  - `rs/kio/verify/Cargo.toml` and `rs/moq-net/verify-verus/Cargo.toml` non-`vstd` deps stay in sync with their parent crate's non-optional `[dependencies]`.
  - 1-for-1 wire JSON field parity between Rust `rs/moq-auth/src/wire.rs::Scope` and JS `js/auth/src/claims.ts::ScopeSchema`.
- Enable `undocumented_unsafe_blocks = "warn"` in `rs/kio/Cargo.toml` and document any remaining undocumented `unsafe` blocks/impls in `rs/kio`.
- Extend `js/common/deps.ts` + `js/common/deps.test.ts` to verify that no package's `exports["."]` transitively imports any module listed in its `package.json` `sideEffects` array.
- Move `Grant`'s one non-restated scope constraint into `rs/moq-auth/src/grant.rs` rustdoc.
- Delete dead/restated prose: `rs/moq-video/DESIGN-native-codecs.md` (plus its stale line in `quest/m3/no-cargo-patch.md`), `.opencode/agent/review.md`, `py/AGENTS.md`, `rs/kio/AGENTS.md`, and `rs/moq-auth/AGENTS.md`.
- Slim root `AGENTS.md`, `REVIEW.md`, and nested `AGENTS.md` files (`rs/`, `rs/moq-net/`, `rs/moq-relay/`, `rs/moq-ffi/`, `js/`) to concise, irreducible domain invariants while keeping the `Quests: ` line and `.claude/skills/quest-*` stubs.
- Local branch `chore/agent-instructions-audit` (`55d8d9d263`) already has a verified implementation of every item above except restoring the `Quests: ` line and `.claude/skills/quest-*` stubs.

Public API: none. Wire: none.
