# [M] Delete moq-e2ee, js/e2ee, and the E2EE draft

## Goal

Remove `rs/moq-e2ee`, `js/e2ee`, `drafts/draft-lcurley-moq-e2ee.md`, and `drafts/moq-e2ee-01.{json,ts}` (plus their workspace entries, benchmarks, docs, and CI/dispatch hooks) until a real product needs end-to-end encryption.

Non-goals: removing `rs/moq-crypto` or `rind`; changing `moq-net` or `hang` wire formats.

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` feature audit): ✅ delete `rs/moq-e2ee`, `js/e2ee`, and `drafts/draft-lcurley-moq-e2ee.md` until a product actually needs E2EE (rejected: wiring E2EE into `hang`/`watch`/`publish`/`moq-cli` now; keeping E2EE parked as-is). Why: `rs/moq-e2ee` (4.8k LOC) and private `js/e2ee` (3.6k LOC) absorbed 159 commits in 90 days despite having zero consumers in `moq` or any internal downstream. Placed in `0.23` because `moq-e2ee` is published on crates.io (`0.0.27`/`0.0.28`) and not exempt in `version.json`.

Decided 2026-12-24 (maintainer): ✅ delete it now, as an approved exception to the additive phase's rule against breaking published APIs (rejected: only marking it unpublished until `0.23`; adding a trusted publisher and releasing it until then). Why: it has no trusted publisher, so `main`'s token-free release would stop partway at it, and no crate on crates.io depends on it. Published versions stay up; publish and yank nothing.

Steps:
- Delete `rs/moq-e2ee/`, `js/e2ee/`, `drafts/draft-lcurley-moq-e2ee.md`, `drafts/moq-e2ee-01.json`, and `drafts/moq-e2ee-01.ts`.
- Remove workspace members and dependencies from root `Cargo.toml`, `package.json`, `Cargo.lock`, `bun.lock`, `rs/Cargo.nix`, `rs/workspace-hack/`, and `drafts/justfile`.
- Remove E2EE references from `sh/dispatch.sh`, `.github/workflows/` (including nightly `protect` benchmark entries), `doc/setup/repository.md`, `doc/concept/hang.md`, and `doc/draft/`.
- Check whether `moq-e2ee` on crates.io should be noted in [retired-names](/quest/0.22.0/release/retired-names.md) and record the removal in the PR’s `## Impact` section for the 0.23 cut’s migration audit (do not overwrite published `0.0.x` crates with an empty stub unless desired; remove any crates.io trusted publisher if unused).
- Run `just check` and `just drafts check`.

Public API: breaking removal of published crate `moq-e2ee` (`js/e2ee` was private/unpublished). Wire: removes experimental `moq-e2ee-01` draft.
