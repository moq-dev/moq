# [M] Remove deprecated public APIs

## Goal

Every deprecated public API across Rust (`#[deprecated]`), TypeScript (`@deprecated`), bindings/FFI (`moq-ffi` and hand-written wrappers), CLI flags, config keys, and environment variables whose replacement shipped in an earlier published release (other than the exclusions in Plan) is removed during the `breaking` phase, with callers and tests updated and each breaking removal listed in the PR's `## Impact` for the cut's `MIGRATE.md` audit.

## Plan

Recurs once per semver-breaking release cycle (while `version.json` `phase = "breaking"` is open):

- **Scope**: search the workspace for `#[deprecated]`, `@deprecated`, deprecated FFI/CLI/config/env surfaces, and `TEMPORARY` shims naming a version already cut. Remove each item whose replacement has already shipped in a published release (`origin/release` / published crates and packages). Leave newly added library API deprecations whose replacement has not yet shipped in a release (CLI flags, config keys, and environment variables are deleted outright per `rs/AGENTS.md`), and keep items excluded below unless the maintainer decides to retire them.
- **Packages outside the shared minor**: every package off the shared minor (`version.json` `exemptions` plus `groups.rust` members, per [RELEASE.md](/RELEASE.md#versions)) keeps its own version line; coordinate removals there with that package's own breaking version bump, which for a member of a `version.json` group (`kio`, `kuic`) moves the whole group with `just version --group <group> <minor>` (or leave tracked in its breaking quest when deferred).
- **Escaped-`/` sending half**: `0.23` decodes a path with an escaped `/` at its end or beside a separator (`a\/`, `a\//b`), or past 32 parts counting every `/`, but refuses to publish, forward, sign, or ask for one, because a `0.22` relay ends its whole announce stream on it. Once no `0.22` relay is left, delete that refusal, marked `TEMPORARY MIGRATION ... at the 0.24 version cut`, with the tests naming it:
  - Rust: `sendable` and `wire_depth` in `rs/moq-net/src/path.rs` and every caller (the encoders there and in `ietf/namespace.rs`, `nameable`, `Mount`, and `mounted` in `model/origin/`, and the claim filter in `Routed::floor` in `lite/subscriber/routed.rs`), with `member` back to a plain `Path::new`, and `signable` in `rs/moq-auth/src/path.rs`.
  - JS: `Path.check` in `js/net/src/path.ts` folds back into `Path.limits`, and `signable` in `js/auth/src/path.ts` into `validate`.
  - Shared fixtures: the `lite` and `namespace` encodings of the path case in `rs/moq-net/fixtures/fuzz.json`, and `signable` in `rs/moq-auth/tests/corpus.json`.
- **Dated entries**: remove the `RETIRED` entries in `sh/size/report.py` once past 2027-01-15.
- **Retired names keep failing**: removed flags, TOML keys, and `MOQ_*` variables stay refused by the root parsers' `unknown_env(prefix = "MOQ_")`, `usage_rs` unknown-flag, and serde `deny_unknown_fields` checks.
- **Exclusions**:
  - Hand-written `rs/libmoq` (retiring as a whole once generated C bindings replace it; keep its `moq_video_encoder_kind` compatibility aliases intact until retirement).
- **Verification**: update all in-repo callers, examples, bindings, and tests; mark the PR title with `!`, list every removed API and its replacement under `## Impact` (leaving `MIGRATE.md` edits to the release cut as `sh/migrate.sh` enforces), and run full local checks plus `just test interop --all` when wire, `moq-ffi`, or gateway surfaces change.
- **Next run**: the PR that finishes a run deletes this quest with `quest rm` and recreates `remove-deprecated-apis.md` in the next breaking cycle's milestone, gated by a `## Waiting` item on `Maintainer (action): version.json phase = "breaking"` (removed by the PR that opens the next `breaking` phase) and requiring the current cycle's breaking cut (each successor `/quest/<v+2>/cycle-cut.md`). Carry forward only intentionally retained exclusions; findings and removals stay in the PR body. Recurrence continues for as long as the repository ships semver-versioned public APIs.

## Waiting

- Maintainer (action): `version.json` `phase = "breaking"`

## Required

- [Cut a new release cycle](/quest/0.24/cycle-cut.md) - removes what `0.23.0` deprecated once it has shipped
