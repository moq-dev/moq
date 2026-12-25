# [M] Tier local just check for fast feedback and add just rs/js fast inner loops

## Goal

Make local `just check` fast by default while keeping full-workspace checks (`dead_code` / `fallow` and whole-repo cross-file Biome) in `strict` (`just ci` and the merge queue), eliminate avoidable rebuilds and lock contention in `sh/xtask`, `rs/*/build.rs`, `sh/rs/select.sh`, `sh/js/install.py`, and `sh/dispatch.sh`, and add cache-aligned `just rs fast` and `just js fast` inner-loop recipes.

Non-goals: dropping any check from `just ci` or the merge queue; duplicating `--workspace` removal or doc/lint lane splitting owned by `/quest/0.22.0/dev-velocity/rs-select-narrow-tests-and-dedup-checks.md`; changing public APIs or runtime behavior.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` inner-loop audit): ✅ make local `just check` fast-by-default by moving `dead_code` (`fallow`) and whole-repo Biome scans to `strict` (`just ci` / merge queue, keeping changed-package Biome in local `just check`), narrow `module gh` locally while keeping repo-wide inventory checks under `CI_STRICT`, use complete per-module memo input patterns, allow narrow `.#rs`/`.#js` dev shells in `sh/dispatch.sh`, scope and parallelize `just rs lint`, isolate `sh/xtask` off `target/.cargo-lock`, fix test-file classification in `sh/rs/select.sh`, add `cargo::rerun-if-changed=build.rs` to the 4 pure-cfg `build.rs` scripts, narrow `rs/libmoq/build.rs`'s rerun inputs off `src/test.rs`, narrow `js/libav` fingerprinting in `sh/js/install.py`, and add `just rs fast` + `just js fast` (rejected: keeping `dead_code` and whole-repo Biome in local `just check`).

Measured local baselines on `azure-arm` (`origin/main`): `cargo fmt --all --check` **8.29 s** (vs **0.09 s** for changed-file `rustfmt`), `sh/rs/crypto.py` **3.6–4.3 s** (11 serial `cargo tree` targets), `sh/gh/test-inventory.py` **2.07 s**, `sh/rs/spawn.py` **1.74 s** + `sh/rs/interval.py` **1.57 s** (two separate full-tree walks), `cargo deny` **1.41 s**, `cargo hakari generate --diff` **1.04 s**, `fallow` (`dead_code`) **~19 s**, plus 4 pure-cfg `rs/*/build.rs` scripts lacking `cargo::rerun-if-changed`.

Implementation (edits the split `sh/dispatch.d/{rust,js,gh}.sh` and `rs/justfile` files after `decouple-dispatch-registries-and-quest-toml.md` lands, leaving `sh/dispatch.d/nix.sh` and `quest.toml` untouched so `nix-cargo-mbx-builder.md` runs in parallel):

1. **Tier local `just check` vs `just ci` (`strict`) and scope `sh/dispatch.sh`**:
   - Mark `module dead_code` `strict` so `fallow` runs in `just ci` / merge queue and when explicitly named in `CHECK_MODULES`, not on every local `just check`.
   - Split Biome's whole-repo cross-file check from local changed-file/changed-package Biome: local `just check` runs Biome on changed files (or changed JS packages) unless config/GritQL/lockfiles changed, while `strict` (`just ci` / merge queue) keeps the full-repo cross-file scan (`noFloatingPromises`, `useExhaustiveSwitchCases`, `noImportCycles`).
   - Keep `module gh` running on every diff under `CI_STRICT` (`just ci` / merge queue, since `sh/gh/check.txt` runs `test-inventory.py` and `select.test.py` over `rs/**` and `js/*/bench/*.ts`), and narrow it **only** for local `just check` (or split the repo-wide inventory checks into a `strict` `gh_inventory` module) so pure local source edits skip workflow/inventory scans while CI and the merge queue never miss an `#[ignore]` or `include_str!` drift.
   - For `memo_key`, keep the whole-tree hash for any `memo` module whose selection scope omits real compile inputs (`rs_snippets`, `carla_bridge`, `relay_free_rust` all compile against `rs/` crates) unless that module declares an explicit, complete `memo_inputs` pattern covering every path it compiles or reads.
   - Allow `sh/dispatch.sh` to run inside narrow `.#rs` or `.#js` dev shells when every selected module's required tools are on `$PATH` (checking a shell marker exported by `mkDevShell` for narrow shells alongside `IN_MOQ_DEV_SHELL`, instead of rejecting narrow shells outright).
2. **Scope and parallelize `just rs lint`**:
   - Run `rustfmt --edition 2024 --check` on changed `.rs` files for scoped diffs (keeping `cargo fmt --all --check` on `--all` or `rustfmt.toml` changes).
   - Gate `sh/rs/crypto.py`, `cargo deny`, `cargo hakari generate --diff`, and `fuzz` lint behind manifest/lockfile/config/fuzz diffs instead of running on pure `.rs` edits.
   - Parallelize `sh/rs/crypto.py`'s 11 target `cargo tree` queries with a worker pool.
   - Combine `sh/rs/spawn.py` and `sh/rs/interval.py` into one single-pass Rust tree scanner (preserving both checks' `.allow` files, error messages, and unit tests).
3. **Eliminate accidental rebuilds, fan-out, and lock contention**:
   - `sh/rs/select.sh:108`: classify direct edits to `#[cfg(test)]`-only source files and directories (`src/**/test.rs`, `src/**/test/**`, `src/**/tests/**`, `src/**/*_test.rs`, `src/**/*_test/**`, `src/**/*_tests.rs`, `src/**/*_tests/**`, matching `select.sh`'s existing `tests?(/|\.rs$)` convention plus `_tests?`) as `target` (testing only the owning crate, not fanning out to every downstream crate), while keeping full library fan-out for non-test `src/` files, `test_support` modules, and files read by other crates via `sh/rs/reads.sh`. Verify in `sh/rs/select.test.py`.
   - `sh/xtask`: pass `--target-dir target/xtask` (separate from workspace `target/`) so `just gh test` / `xtask` never blocks on `target/.cargo-lock` held by workspace Cargo builds.
   - Add `println!("cargo::rerun-if-changed=build.rs");` to the 4 `build.rs` scripts that only read `CARGO_CFG_*` / `CARGO_FEATURE_*` (`rs/kuic-sock/build.rs`, `rs/moq-relay/build.rs`, `rs/moq-video/build.rs`, `rs/workspace-hack/build.rs`). Leave `rs/moq-gst/build.rs` untouched (its `gst_plugin_version_helper::info()` reads git state to embed `COMMIT_ID`).
   - Narrow `rs/libmoq/build.rs`'s `cargo::rerun-if-changed` directives to the non-test source files `cbindgen` reads (excluding `rs/libmoq/src/test.rs`), keeping `rs/libmoq/src/test.rs` as a white-box unit test inside `libmoq` (which is `crate-type = ["staticlib"]` and uses `super::*` / `crate::ffi`).
   - Narrow `js/libav` input fingerprinting in `sh/js/install.py` so edits outside `js/libav/` avoid unnecessary `libav` fingerprint work.
4. **Add cache-aligned inner-loop recipes (`just rs fast` and `just js fast`)**:
   - `just rs fast <crate> [filter]`: runs scoped `cargo nextest run` (or `cargo clippy` with a flag) aligned with workspace feature flags / `mbx` cache keys so iterative single-crate edits get multi-second feedback without triggering full `just check` or `--workspace`.
   - `just js fast <pkg> [filter]`: runs scoped `bun test`, package `tsc --noEmit`, and changed-file `biome check` for one JS package without running `fallow`, whole-repo Biome, or unrelated package builds.
   - Document both briefly in `doc/setup/dev.md` and `CONTRIBUTING.md`.
5. **Verify**:
   - Measure before/after local `just check` latency on a 1-file Rust edit (`rs/moq-net/src/model/track/test.rs` and a non-test `.rs` edit) and a 1-file JS edit (`js/net/src/`), plus `just rs fast` and `just js fast`, via `quest gate`.
   - Run `just gh test`, `just rs check`, and `just ci`.

Public API: none. Wire: none.

## Required

- [Auto-discover tooling tests/benches, split sh/dispatch.sh and rs/justfile, and group quest.toml tooling tasks](/quest/0.22.0/dev-velocity/decouple-dispatch-registries-and-quest-toml.md) - splits `sh/dispatch.sh` into `sh/dispatch.d/` and `rs/justfile` into core vs `rs/manual.just` first so tiering and `fast` recipe edits land without orchestration conflicts

## Related

- [Narrow test rs builds off --workspace and deduplicate check rs passes](/quest/0.22.0/dev-velocity/rs-select-narrow-tests-and-dedup-checks.md) - complementary `sh/rs/select.sh` and `check rs` lane deduplication
- [Replace crate2nix and rs/Cargo.nix with pure-Nix Cargo and mbx cache reuse](/quest/0.22.0/dev-velocity/nix-cargo-mbx-builder.md) - runs in parallel after the dispatch split on disjoint `sh/dispatch.d/nix.sh`
- [Isolate @moq/net and @moq/watch test shards](/quest/0.22.0/dev-velocity/js-test-shard-isolation.md) - parallel JS test velocity work
