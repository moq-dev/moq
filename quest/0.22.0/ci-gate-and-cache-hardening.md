# [S] Harden CI proof selectors, persistent CMake/Rattle/xtask caches, and weekly schedule ordering

## Goal

Close every verified silent-skip, stale-cache, and schedule-ordering gap introduced by the 2027-01-01/02 CI optimization wave ([#15175](https://github.com/moq-dev/moq/pull/15175), [#15178](https://github.com/moq-dev/moq/pull/15178), [#15181](https://github.com/moq-dev/moq/pull/15181), [#15182](https://github.com/moq-dev/moq/pull/15182), [#15184](https://github.com/moq-dev/moq/pull/15184), [#15230](https://github.com/moq-dev/moq/pull/15230), [#15246](https://github.com/moq-dev/moq/pull/15246)), backed by deterministic negative-control tooling tests.

Non-goals: reversing the main-queue tiering decisions from [#15222](https://github.com/moq-dev/moq/pull/15222) / [#15230](https://github.com/moq-dev/moq/pull/15230); replacing `queue-nvidia.yml` path generation here (tracked in [ci-generate-path-selectors.md](/quest/0.23.x/ci-generate-path-selectors.md)); changing public APIs or wire formats.

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ harden all verified CI gate and cache blind spots in one focused `[S]` `0.22.0` quest.

### Verified gaps to fix

1. **`kani_changed` misses `#[cfg_attr(kani, ...)]` + weekly schedule inversion + stale doc ([#15230](https://github.com/moq-dev/moq/pull/15230)):**
   - **`sh/dispatch.d/proofs.sh:28`:** Extend the `kani_changed` marker regex from `cfg\((.*[(,])?[[:space:]]*kani[[:space:]]*[,)]` to `cfg(_attr)?\((.*[(,])?[[:space:]]*kani[[:space:]]*[,)]` (already used in `rs/kuic/src/range_set/array_range_set.rs:26`), and add a test case in `sh/dispatch-query.test.py`.
   - **`.github/workflows/weekly.yml:16` vs `.github/workflows/weekly-release.yml:12,88`:** `weekly-release.yml` runs on Saturday 12:00 UTC (release-blocking `just gate -proofs`, which includes `rattle_miri`), 24 hours *before* Sunday's signal-only `weekly.yml`, so a mid-week `rattle_miri` regression fails the release gate first. Reorder `weekly.yml` ahead of `weekly-release.yml` (e.g., Friday/early Saturday) or align them so weekly signal runs before the Saturday release gate.
   - **`rs/AGENTS.md:11`:** Update ``(`just ci` runs diff-scoped proofs)`` to note that Kani runs on proof/setup edits in `just ci` and in full weekly/on `release`.
2. **Persistent queue CMake cache staleness hazards ([#15182](https://github.com/moq-dev/moq/pull/15182)):**
   - **`sh/cpp/in-tree/toolchain.sh:12-28`:** Include `sh/cpp/in-tree/toolchain.sh`, `sh/build-ffi.sh`, `.cargo/config.toml`, and compiler/linker flag env vars (`NIX_CFLAGS_COMPILE`, `NIX_LDFLAGS`, `CFLAGS`, `CXXFLAGS`, `LDFLAGS`, `CMAKE_C_FLAGS`, `CMAKE_CXX_FLAGS`) in `identity`.
   - Replace the hardcoded consumer unlink list on line 28 with a drift-checked list (asserting in `sh/cpp/in-tree/toolchain.test.py` that every `add_executable(...)` under `c/moq/test/`, `cpp/moq/test/`, and `test/interop/clients/cpp/` is covered) or dynamically unlink test executables under `$build/test*` so newly added test binaries can never silently run stale against a prior merge group's `libmoq_ffi.a`.
3. **`check_rattle_miri` widening gap, non-atomic stamp, and non-recursive fixture check ([#15181](https://github.com/moq-dev/moq/pull/15181)):**
   - **`sh/dispatch.d/rattle.sh:54, 64-70`:** Widen both the `rattle_miri` module selector scope at `:54` (`sh/dispatch.sh:271` checks module scope before `CHECK_MODULES` skips the PR predicate) AND `check_rattle_miri` at `:64-70` to share `check_rattle`'s widening check (`^(rs/|vectors/|\.cargo/|\.config/|Cargo\.(toml|lock)$|rust-toolchain\.toml$|flake\.(nix|lock)$)`), and test an explicitly requested `CHECK_MODULES=rattle_miri` run on a pure `rs/moq-net/` or `vectors/protocol/lite08.json` diff so `lite07_cases`/`moq_host`/`ietf_cases` are not skipped.
   - **`sh/rattle-rust.sh:114`:** Write `$link.stamp` atomically via a PID-suffixed temp file + `mv -f`.
   - **`sh/quest-tasks.test.py:187`:** Change `.glob("tests/*.rs")` to `.rglob("*.rs")` so `fixture!` calls inside `tests/<subdir>/mod.rs` cannot escape `quest.toml` input validation.
4. **`sh/xtask` path-dep guard, `sh/gh/check.sh`, `sh/dispatch.sh`, `select.test.py`, `instructions.yml`, and `media-features.sh` ([#15175](https://github.com/moq-dev/moq/pull/15175), [#15178](https://github.com/moq-dev/moq/pull/15178), [#15182](https://github.com/moq-dev/moq/pull/15182), [#15184](https://github.com/moq-dev/moq/pull/15184), [#15246](https://github.com/moq-dev/moq/pull/15246)):**
   - **`sh/xtask.test.py`:** Assert every non-dev workspace path dependency in `rs/xtask/Cargo.toml` is listed in `sh/xtask`'s `inputs=(...)`.
   - **`sh/gh/check.sh:15`:** Replace `grep -qE "^$group "` with exact token matching (`awk -v g="$group" '$1 == g { found=1 } END { exit !found }' "$list"`) so regex arguments fail closed. Also add `bun.lock` to `gh_groups[workflows]` and `gh_groups[rust]` in `sh/dispatch.d/gh.sh:13,16`.
   - **`sh/dispatch.sh:529`:** Handle no-match status `1` on *both* `grep -zE "$filter"` and the downstream `grep -zv '^quest/'` in `snapshot_for` (while still failing on genuine grep errors `>= 2`) so an empty-match memo filter cannot crash the pipeline under `set -euo pipefail`.
   - **`sh/rs/select.test.py:974-976`:** Pass `-c grep.threads=8` to `git grep` (matching `#15246`) and resolve crate names via `cargo metadata` instead of `path.split("/")[1]` (which breaks on nested crates like `rs/kio/macros`).
   - **`.github/workflows/instructions.yml:70` & `sh/rs/instructions.sh`:** Add `restore-keys: instructions-v1-${{ runner.os }}-${{ runner.arch }}-${{ steps.toolchain.outputs.id }}-` so Monday 00:00–07:00 UTC bisects hit Sunday's cache, and add a unit test for `sh/rs/instructions.sh trim`.
   - **`sh/rs/media-features.sh:69-71`:** Add `render` to the Windows `cross-lint.sh --lib-only` feature list (`rs/moq-video/Cargo.toml:161-163` moved D3D12/Security Windows features under `render`), and guard Nix `cross-lint.sh` invocation when `nix` is unavailable on native Windows/macOS hosts.

### Verification

- Add negative-control tests in `sh/dispatch-query.test.py`, `sh/cpp/in-tree/toolchain.test.py`, `sh/xtask.test.py`, `sh/gh/check.test.py` (or existing gh tooling test), and an instructions `trim` test proving each guard catches the exact drift/bug it prevents.
- Run `just gh test`, `just gh check`, and `just ci`.

Public API: none. Wire: none.

## Related

- [#15175](https://github.com/moq-dev/moq/pull/15175), [#15178](https://github.com/moq-dev/moq/pull/15178), [#15181](https://github.com/moq-dev/moq/pull/15181), [#15182](https://github.com/moq-dev/moq/pull/15182), [#15184](https://github.com/moq-dev/moq/pull/15184), [#15230](https://github.com/moq-dev/moq/pull/15230), [#15246](https://github.com/moq-dev/moq/pull/15246) - source PRs audited
