# [M] Add targeted Rust xtask for shared relay harness and slim justfiles

## Goal

Introduce a lean Rust `rs/xtask` binary that unifies the three duplicated relay test/bench/demo harnesses (`test/lib/harness.sh` + `reserve.sh`, `bench/relay.sh` + `lock.py`, and `sh/demo/{ca,cert,port,wait}.sh`) with O(N) batch port reservation and a widened port window for concurrent large runs, provides shared SDK manifest helpers for [sdk-directory-and-manifest](/quest/0.22.0/repo-layout/sdk-directory-and-manifest.md), and collapses the repository's 32 `justfile`s down to ~5 thin top-level menus while letting `quest.toml` and `swole` own task selection and caching.

Non-goals: building a competing task runner or replacing `quest.toml` / `swole test` caching; rewriting `sh/version.py`'s `release-plz` integration ahead of [release-rust2](/quest/m3/release-rust2.md); rewriting every standalone test script in `test/` or `bench/`.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ targeted Rust `rs/xtask` for shared stateful plumbing (unified relay harness + SDK manifest plumbing) and collapsing 32 `justfile`s into ~5, letting `quest.toml` + `swole` own task selection and caching (rejected: full `sh/` replacement including `sh/dispatch.sh`/`sh/rs/select.sh`; minimal Python/Bash cleanup without `xtask`).

Subsumes the retired `quest/m4/harness-port-reserve.md` so port reservation has a single owner (implementing all of its capacity, concurrency, and linear-time requirements inside `rs/xtask`). Placed at `rs/xtask` (not `tools/xtask`) so it fits the existing `rs/*` workspace glob, `rs/Cargo.nix`, `workspace-hack`, and `pyproject.toml` sdist assumptions.

Steps:

1. **Create `rs/xtask`** (non-published workspace member with lightweight dependencies only, zero heavy media crates):
   - **Unified relay harness (`xtask harness`)**:
     - Ephemeral cert/key generation, temporary `moq-relay` startup + socket-ownership readiness check, host benchmark lock, and process-group teardown on exit/SIGINT/SIGTERM.
     - **Linear-time, high-capacity port reservation**: advance a per-run cursor past the last reserved port (wrapping to `HARNESS_PORT_BASE` at the window end), support reserving N ports in a single call, widen the reservation window from 501 ports to several thousand so multiple 162-port mesh replays fit concurrently on one host, preserve atomic reservation under advisory lock + stale-owner PID/start-time detection, and keep explicit `wanted` port behavior.
     - Unit tests proving: (a) reserving a few hundred ports scales linearly in N (not quadratically), (b) two concurrent runs never share a port, and (c) before/after timing of a 32-relay mesh replay's port reservation recorded in PR Validation.
   - Migrate `test/lib/harness.sh` + `reserve.sh`, `bench/relay.sh` + `lock.py`, and `sh/demo/{ca,cert,key,port,wait}.sh` to delegate to `xtask harness`, deleting the duplicated Bash/Python implementations.
   - **SDK manifest plumbing (`xtask sdk`)**: load `sdk/manifest.toml` for [sdk-directory-and-manifest](/quest/0.22.0/repo-layout/sdk-directory-and-manifest.md) (check, bench, doc-samples, and staging dispatch). Leave `sh/version.py`'s `release-plz` flow untouched until [release-rust2](/quest/m3/release-rust2.md) replaces `release-plz`.
2. **Collapse 32 `justfile`s down to ~5**:
   - Keep a thin root `justfile` plus at most 4-5 module justfiles (`rs`, `js`, `sdk`, `test`/`bench`, `.github`).
   - Fold per-demo `demo/*/justfile` recipes into a single `demo/justfile` (or root `just demo <name>`) and fold per-language binding recipes into `sdk/justfile` (leaving `infra/*/justfile` to [extract-infra-to-moq-dev](/quest/0.24/extract-infra-to-moq-dev.md) or folding them into `infra/justfile`).
   - Move multi-line inline bash job pools out of `rs/justfile` and `.github/justfile` into `rs/xtask` subcommands.
3. Verify with `just ci`, `just test harness`, and `just gh test`.

Public API: none. Wire: none.

## Related

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - owns task selection and caching so `rs/xtask` stays focused on shared plumbing
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - owns Rust test caching
- [Replace release-plz with rust2-release](/quest/m3/release-rust2.md) - replaces the Rust release engine (`sh/version.py`'s `release-plz` flow stays untouched until then)
