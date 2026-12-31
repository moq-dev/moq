# [S] Generate proof and Miri path selectors in proofs.sh and quest.toml from cargo metadata and snek.toml

## Goal

Eliminate hand-maintained transitive Cargo/Rattle dependency path lists across `sh/dispatch.d/proofs.sh` and `quest.toml` (`[tests.kani_*]`, `[tests.verus_*]`, and `[tests.rattle_miri_*]`) by adding a single deterministic `--write` / `--check` generator derived from `cargo metadata` (workspace + proof/harness `Cargo.toml` manifests) and `snek.toml`, wired into `just fix` and `just gh check`.

Non-goals:
- Changing which proofs or Miri harnesses run for a given diff (generated closures must match the current verified closures, preserving `sh/dispatch.d/proofs.sh`'s slowest-first registration order).
- Touching `.github/workflows/queue-nvidia.yml` (whose `on.push.paths` intentionally uses broad `rs/**`, `rattle/**`, and `sh/rs/**` globs verified by `sh/gh/queue-nvidia-paths.test.ts`) or `sh/dispatch.d/rattle.sh` (which already computes harnesses dynamically via `sh/rattle-rust.sh miri --list`).
- Replacing `quest.toml`'s static TOML format or `quest` CLI's task-caching contract.

## Plan

Decided 2026-12-30 (maintainer, 24h PR audit `/quest-plan`):
- ✅ Plan a `0.23.x` `[S]` quest adding a `--write` / `--check` path-sync generator derived from `cargo metadata` + `snek.toml` (rejected: putting it in `0.22.0`; keeping hand-maintained lists + drift tests).

### Background

`#15027` and `#15028` grew `quest.toml` to 895 lines with 19 `[tests.{kani,verus,rattle_miri}_*]` path blocks duplicated alongside `sh/dispatch.d/proofs.sh`. Meanwhile `sh/quest-tasks.test.py` already computes the exact transitive closures from `cargo metadata` and `snek.toml` solely to assert that the hand-typed copies did not drift.

### Steps

1. **Create one generator script (`sh/sync-paths.py --check | --write`)**:
   - Compute each Kani proof's workspace dependency closure from root `cargo metadata --locked --format-version 1 --no-deps`, and each Verus proof's closure from its own `rs/<crate>/verify*/Cargo.toml` manifest (matching `sh/quest-tasks.test.py`'s exact closure rules so e.g. `verus kongest` does not pull in workspace `kio`).
   - Compute each Rattle Miri harness's transitive Rattle crate closure from `snek.toml` / `rattle/*/snek.toml` PLUS its Rust workspace path dependencies from `rattle/<harness>/Cargo.toml` (e.g. `rattle_miri_lite07_cases`'s `rs/moq-net/`, `rs/kio/`, etc.), while leaving non-derived hand-written `inputs` (such as `vectors/protocol/` on `rattle_miri_ietf_cases`) untouched.
   - Update only the generated closure arguments/arrays in place without altering ordering or hand-written metadata:
     1. `sh/dispatch.d/proofs.sh`: update only the dependency-closure argument on each existing `proof kani|verus <crate> '<closure>'` line, preserving the existing slowest-first line order (never reordering to `rs/manual.just`'s order).
     2. `quest.toml`: update only the generated `paths = [...]` arrays on `[tests.rattle_miri_*]`, `[tests.kani_*]`, and `[tests.verus_*]` stanzas, keeping `inputs`, `run`, `tier`, and `os` hand-written.
   - `--check` exits non-zero with a concise diff telling the contributor to run `just fix` (or `python3 sh/sync-paths.py --write`).
2. **Wire into `just fix` and `just check` / `just gh check`**:
   - Run `python3 sh/sync-paths.py --check` in `just gh check` (and register its inputs in `sh/dispatch.d/gh.sh` / `quest.toml` so manifest or `snek.toml` edits trigger it).
   - Run `python3 sh/sync-paths.py --write` in `just fix` when manifests, `snek.toml`, or `rs/manual.just` changed.
3. **Keep an independent closure oracle**:
   - Keep `sh/quest-tasks.test.py`'s independent closure checks (`test_proofs_follow_their_cargo_closure`, `test_each_miri_task_reads_its_harness`, and module-to-task coverage invariants) intact so a bug in `sh/sync-paths.py` cannot silently agree with itself under `--check`.
   - Add unit tests for `sh/sync-paths.py` covering known-closure fixtures (build deps included, dev deps excluded, slowest-first line order preserved, hand-written `inputs` preserved), idempotence (`--write` followed by `--check`), and negative-control failure when a generated path entry is dropped or stale.

### Verification

- `python3 sh/sync-paths.py --write` followed by `python3 sh/sync-paths.py --check` (zero diff on clean tree)
- `just gh check` and `just gh test`
- `just check` and `just ci`

Public API: none. Wire: none.

## Related

- [ci: run diff-scoped Verus, Kani, and Agda proofs in just ci](https://github.com/moq-dev/moq/pull/15027)
- [ci: run diff-scoped Rattle Miri, minimal features, and nightly fuzz smoke](https://github.com/moq-dev/moq/pull/15028)
- [Scope queue-nvidia push triggers and fix weekly CI audits and timeouts](https://github.com/moq-dev/moq/pull/15055)
