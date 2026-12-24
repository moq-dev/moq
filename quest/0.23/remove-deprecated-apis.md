# [M] Remove deprecated public APIs

## Goal

Every deprecated public API across Rust (`#[deprecated]`), TypeScript (`@deprecated`), bindings/FFI (`moq-ffi` and hand-written wrappers), CLI flags, config keys, and environment variables whose replacement shipped in an earlier published release (other than the exclusions in Plan) is removed during the `breaking` phase, with callers and tests updated and each breaking removal listed in the PR's `## Impact` for the cut's `MIGRATE.md` audit.

## Plan

Recurs once per semver-breaking release cycle (while `version.json` `phase = "breaking"` is open):

- **Scope**: search the workspace for `#[deprecated]`, `@deprecated`, and deprecated FFI/CLI/config/env surfaces. Remove each item whose replacement has already shipped in a published release (`origin/release` / published crates and packages). Leave newly added deprecations whose replacement has not yet shipped in a release, and keep items excluded below unless the maintainer decides to retire them.
- **Packages outside the shared minor**: every package off the shared minor (`version.json` `exemptions` plus `groups.rust` members, per [RELEASE.md](/RELEASE.md#versions)) keeps its own version line; coordinate removals there with that package's own breaking version bump, which for a member of a `version.json` group (`kio`, `kuic`) moves the whole group with `just version --group <group> <minor>` (or leave tracked in its breaking quest when deferred).
- **No-replacement deprecations**: also remove `moq_relay::cache::Cache::duration`, `moq_net::origin::Config::cache_duration`, and `moq_net::broadcast::Info::cache_duration` (deprecated with no replacement), together with `moq-net`'s `max_age_bound`/`stale_naming_bound`/`demand_bound` ceiling helpers and the tests asserting that ceiling (`rs/moq-tokio/tests/integration/max_age.rs`, `rs/moq-net/tests/integration/open_group_past_ceiling.rs`).
- **Escaped-slash shims**: remove the ones marked `TEMPORARY MIGRATION ... at the next version cut` together, in `rs/moq-net/src/path.rs` (`wire_depth`), `rs/kixel-net/src/path/mod.rs`, `rs/moq-auth/src/path.rs`, `js/net/src/path.ts`, and `js/auth/src/path.ts`. Every caller keeps its `MAX_PARTS` check and counts `Path::parts` instead, in both languages, with the tests that pin the old count updated.
- **Boundary-overlap shim**: delete the receive-side exception for `moq-cli` 0.22.0-0.22.4 publishers, marked `TEMPORARY MIGRATION ... delete in 0.23`: `Rule` in `rs/moq-net/src/model/track/spans.rs` with `Producer::mark_received`, `#floorAfter` and the received copy's `>` in `js/net/src/track.ts`, the tests naming them, and the `just test wire-compat` case (`test/interop/compat/boundary.sh` and its `boundary` clients). Every group then follows the strict rule.
- **Exclusions**:
  - Hand-written `rs/libmoq` (retiring as a whole once generated C bindings replace it; keep its `moq_video_encoder_kind` compatibility aliases intact until retirement).
  - Hidden deprecated CLI/env/config spellings reported through `moq_tokio::cli::Deprecated` (`rs/moq-crypto/src/cli.rs`, e.g. `--client-*`, `--server-*`, `--cluster-connect-api`, and legacy relay auth fields) that exist solely to fail with migration guidance, unless explicitly retired.
- **Verification**: update all in-repo callers, examples, bindings, and tests; mark the PR title with `!`, list every removed API and its replacement under `## Impact` (leaving `MIGRATE.md` edits to the release cut as `sh/migrate.sh` enforces), and run full local checks plus `just test interop --all` when wire, `moq-ffi`, or gateway surfaces change.
- **Next run**: the PR that finishes a run deletes this quest with `quest rm` and recreates `remove-deprecated-apis.md` in the next breaking cycle's milestone (`0.24` under version-named milestones), gated by a `## Waiting` item on `Maintainer: version.json phase = "breaking"` (removed by the PR that opens the next `breaking` phase) and requiring the current cycle's breaking cut (`/quest/0.24/cycle-cut.md` for the run after `0.23`, then each successor `/quest/<v+2>/cycle-cut.md`). Carry forward only intentionally retained exclusions; findings and removals stay in the PR body. Recurrence continues for as long as the repository ships semver-versioned public APIs.

## Waiting

- Maintainer (action): open `version.json` `phase = "breaking"` for the next breaking release cycle, and remove this wait item in the phase-opening PR (or when unparking the breaking milestone). Check: `version.json` reads `"phase": "breaking"`.
