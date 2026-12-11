# [M] Add targeted Rust xtask for shared relay harness and slim justfiles

## Goal

Introduce a lean Rust `tools/xtask` binary that unifies the three duplicated relay test/bench/demo harnesses (`test/lib/harness.sh` + `reserve.sh`, `bench/relay.sh` + `lock.py`, and `sh/demo/{ca,cert,port,wait}.sh`) and shared version/SDK/packaging plumbing, and collapse the repository's 32 `justfile`s down to ~5 thin top-level menus while letting `quest.toml` and `swole` own task selection and caching.

Non-goals: building a competing task runner or replacing `quest.toml` / `swole test` caching; rewriting every standalone test script in `test/` or `bench/`.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ targeted Rust `tools/xtask` for shared stateful plumbing (unified relay harness + SDK/version/staging helpers) and collapsing 32 `justfile`s into ~5, letting `quest.toml` + `swole` own task selection and caching (rejected: full `sh/` replacement including `sh/dispatch.sh`/`sh/rs/select.sh`; minimal Python/Bash cleanup without `xtask`).

Steps:

1. **Create `tools/xtask`** (a non-published workspace member excluded from `default-members` or lightweight enough to build fast with zero heavy media deps):
   - **Unified relay harness (`xtask harness`)**: ephemeral cert/key generation, O(1) cursor-advancing port reservation (superseding the quadratic scan in [harness-port-reserve](/quest/m4/harness-port-reserve.md)), temporary `moq-relay` startup + socket-ownership readiness check, host benchmark lock, and process-group teardown on exit/SIGINT/SIGTERM.
   - Migrate `test/lib/harness.sh` + `reserve.sh`, `bench/relay.sh` + `lock.py`, and `sh/demo/{ca,cert,key,port,wait}.sh` to delegate to `xtask harness`, deleting the duplicated Bash/Python implementations and keeping unit tests in `tools/xtask` via `cargo nextest`.
   - **Shared version and staging plumbing (`xtask version`, `xtask sdk`)**: replace the regex/jq/awk glue in `sh/version.py` (using `toml_edit` / `serde_json` directly, keeping `release-plz` compatibility until `release-rust2` lands) and prepare the `sdk/manifest.toml` loader for [sdk-directory-and-manifest](/quest/0.22.0/repo-layout/sdk-directory-and-manifest.md).
2. **Collapse 32 `justfile`s down to ~5**:
   - Keep a thin root `justfile` plus at most 4-5 module justfiles (`rs`, `js`, `sdk`, `test`/`bench`, `.github`).
   - Fold per-demo `demo/*/justfile` recipes into a single `demo/justfile` (or root `just demo <name>`) and fold per-language binding recipes into `sdk/justfile` (leaving `infra/*/justfile` alone if [extract-infra-to-moq-dev](/quest/0.24/extract-infra-to-moq-dev.md) removes them, or folding them into `infra/justfile`).
   - Move any multi-line inline bash job pools out of `rs/justfile` and `.github/justfile` into `tools/xtask` subcommands.
3. Verify with `just ci`, `just test harness`, and `just gh test`.

Public API: none. Wire: none.

## Related

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - owns task selection and caching so `xtask` stays focused on shared plumbing
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - owns Rust test caching
- [Reserving N harness ports costs time linear in N](/quest/m4/harness-port-reserve.md) - solved directly by `xtask harness`'s O(1) port reservation
- [Replace release-plz with rust2-release](/quest/m3/release-rust2.md) - replaces the Rust release engine `version` interacts with
