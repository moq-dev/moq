# [M] Move heavy strict checks async out of just ci to Nightly and release checks

## Goal

Rebalance `just ci` (and the `main` merge queue) so the highest-CPU-burn checks that do not need per-PR synchronous blocking run asynchronously post-merge (daily Nightly + pre-release verification via `weekly-release.yml` / `release` branch `just gate`, and later `quest.toml`'s `release-gate` tier once [release checks](/quest/0.24/release-checks.md) lands) instead of burning hundreds of CPU-hours/week across every local `just ci` (1,944 runs, 237.3h CPU in 7 days) and merge-queue run (651 runs, 38.8h wall on 64-core ARM64):

- **`rattle_miri`:** Measured at 4,217-14,487 CPU-s (1.2-4.0 CPU-h) and 8-18 min wall per Rattle queue run (`53093144563`, `53085415265`, `53161581837`), plus local Linux `just ci`. Hand-written Rust Miri (`just rs miri`) is already async (Weekly), while Rattle's generated Rust is already formally proved by `snek prove` on every PR.
- **`check rattle` `--release` pass:** Compiles and runs all Rattle harnesses a second time in release mode (~3,000-4,500 CPU-s per run), duplicating debug coverage (`snek prove` + debug nextest) on every PR.
- **`kani_*` formal proofs:** `kani_kuic` alone measured 735 CPU-s (196s wall) on `53161581837`; any edit to `rs/kio/src/` triggers all 7 Kani suites serially in `lane=kani`. Fast proofs (`verus_*` ~1s, `agda` <1s Nix cache hit) stay in `just ci`.
- **`rs_minimal`:** Measured at 56-274 CPU-s and 51-243s wall (32 serial `cargo check --no-default-features` invocations on a `kuic` PR, >90% spent in `--all-targets` on transitive dependents). Note that Nightly `Features (crates)` runs `--workspace --all-targets --no-default-features` (which unifies features across crates) and `Features (isolated)` checks only a fixed list that omits crates such as `moq-tokio` and `qmux`; therefore any per-PR cut of `rs_minimal` must be paired with running `rs_minimal --all` (or equivalent per-crate checks) in Nightly `features.yml` so no crate loses isolated `--no-default-features` coverage.
- **`dead_code` (`fallow`) and full-repo `biome` under `CI_STRICT`:** Measured at 35 CPU-s (`fallow`) + 34 CPU-s (full-repo `biome` even on 1-file TS edits) per JS PR (`53078734008`); dead exports never break runtime correctness and Nightly/Weekly Gate already checks the whole repo.
- **`AGENTS.md` local interop requirement:** `AGENTS.md` currently directs every wire, `moq-ffi`, or gateway PR to run `just test interop --all` (which builds frozen Go/Kotlin/Swift/GStreamer clients and contributed to 658 `just test` runs / 99.2h wall / 9m avg / 16.7m p90), even after `#15029` moved frozen bindings to Nightly.

Non-goals: dropping any check without keeping async coverage; modifying `quest/0.24/release-checks.md` or `quest/0.24/nightly-batch.md` silently (each conflict with those settled plans is surfaced explicitly in `## Waiting` below); moving fast blocking checks (`check rs`, `test rs`, `rs_cross`, `rs_send_depth`, `rs_doc`, `verus_*`, `agda`, `snek prove`, `js`, `js_test`, changed-file `biome`, active `py`/`c`/`cpp`) out of `just ci`.

## Plan

Because removing or narrowing any blocking check from `just ci` / the `main` merge queue (or editing `AGENTS.md`, or revising tiers settled in [nightly batch](/quest/0.24/nightly-batch.md) and [release checks](/quest/0.24/release-checks.md)) is a trust-boundary / gate-policy decision, every choice is listed in `## Waiting` below for explicit maintainer approval before implementation. Pure zero-weakening compute optimizations are split into separate ready quests in `0.22.0` so they can land immediately.

**Important context on current release gating (before `quest/0.24/release-checks.md` lands):**
- `quest.toml` does not yet have a `release-gate` tier (that waits on `kixel-ai/quest`'s `release-check-target` in `/quest/0.24/release-checks.md`). Today, releases are gated by `release` branch's `queue-build.yml` (`just gate`), `nightly.yml`, and `weekly-release.yml` (which runs `just gate -proofs`).
- Both `/quest/0.24/release-checks.md` (2026-12-27) and `/quest/0.24/nightly-batch.md` (2026-12-24) currently classify `miri` and `kani` as weekly signal-only rather than release-blocking. Any choice below that moves a check out of `just ci` must therefore explicitly choose whether it stays in `just gate` / `weekly-release.yml` (blocking `release` cuts today) or returns to signal-only Nightly/Weekly, and update `/quest/0.24/nightly-batch.md` and `/quest/0.24/release-checks.md` to match so the plans stay consistent.

### Implementation (once `## Waiting` decisions are settled)

1. **`rattle_miri` & Rattle `--release` pass (if approved):**
   - Remove `rattle_miri` from `sh/dispatch.d/rattle.sh`'s default `just ci` selection (keeping it runnable via `CHECK_MODULES=rattle_miri` and in `just gate` if release-blocking is chosen, or in `nightly.yml` / `suite-tests.yml` if signal-only).
   - Update `sh/rattle-rust.sh` so default `just rattle-rust` runs debug nextest + parity, with `--release` run in `nightly.yml` / `weekly-release.yml` / `just gate` per the chosen option.
   - Reconcile `/quest/0.24/nightly-batch.md` and `/quest/0.24/release-checks.md` with the picked tier.
2. **`kani_*` proofs (if approved):**
   - Keep `verus_*` and `agda` in `just ci` (`sh/dispatch.d/proofs.sh`).
   - If the proof-edit-only trigger is chosen: in `sh/dispatch.d/proofs.sh`, trigger `kani_<crate>` in `just ci` only when a changed file under `rs/<crate>/` contains `kani::proof` or `cfg(kani)` (note: only `moq-auth` keeps its harness in `verify/`; the other 6 crates keep proofs under `rs/<crate>/src/`, e.g. `rs/kuic/src/*/proofs.rs`, `rs/kongest/src/pacer/proofs.rs`) or when `rs/<crate>/verify*/`, `rs/manual.just`, or `nix/kani.nix` changed; add a test in `sh/dispatch-query.test.py` verifying every registered Kani crate's proof files trigger its Kani task.
   - Depending on the chosen cadence, call `suite-kani.yml` from daily `nightly.yml` (reversing `nightly-batch.md`'s 2026-12-24 weekly-only tier) or keep `suite-kani.yml` weekly in `weekly.yml`, and update `/quest/0.24/nightly-batch.md` / `/quest/0.24/release-checks.md` accordingly.
3. **`rs_minimal` (if approved):**
   - If narrowed per-PR: restrict `sh/rs/select.sh`'s `minimal` action in `just ci` to `--lib` on directly seeded crates only (dropping `--all-targets` on transitive dependents, cutting `53161581837` from 243s / 274 CPU-s to ~10-15s), AND add full `just rs minimal --all` (`--lib` + `--all-targets` across every workspace library with features) to `features.yml`'s `isolated` shard (running without `workspace-hack`!) and keep full `rs_minimal` in `just gate` so crates like `moq-tokio` and `qmux` never lose coverage.
   - If moved completely async: remove `rs_minimal` from `just ci`, add `just rs minimal --all` to Nightly `features.yml` (`isolated` shard) and keep it in `just gate` (`release` branch queue + `weekly-release.yml`).
4. **`dead_code` and strict `biome` (if approved):**
   - Keep `dead_code` (`fallow`) in `just gate` (`release` branch queue + `weekly-release.yml`) and daily `nightly.yml`, removing it from per-PR diff-scoped `just ci`.
   - In `sh/dispatch.d/js.sh:check_biome`, stop forcing whole-repo `just biome` under `CI_STRICT` when `full=` did not match; lint changed files in `just ci` and rely on `full=` edits plus `just gate` / Nightly for whole-repo scans.
5. **`AGENTS.md` interop guidance (if approved):**
   - Update `AGENTS.md`'s Cross-Package Sync line from `just test interop --all` to `just test interop --changed origin/main` (paired with [scope local interop to active bindings](/quest/0.22.0/ci-interop-active-default-and-scope.md)), leaving the full 9-client matrix including frozen Go/Kotlin/Swift to Nightly `interop.yml`.
6. **Tests & docs:**
   - Update `sh/dispatch-query.test.py`, `sh/quest-tasks.test.py`, `sh/rs/select.test.py`, `CONTRIBUTING.md`, `quest.toml`, `/quest/0.24/nightly-batch.md`, and `/quest/0.24/release-checks.md` to match the approved policy, and run `just gh check`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Waiting

- Maintainer: Move `rattle_miri` (4.2k-14.5k CPU-s / 8-18m per Rattle run) and `just rattle-rust`'s `--release` pass (~3k-4.5k CPU-s) out of blocking `just ci`? Note: `quest/0.24/release-checks.md` and `nightly-batch.md` currently classify Miri as weekly signal-only (and `weekly-release.yml` runs `just gate -proofs`), so moving `rattle_miri` out of `just ci` either keeps it weekly signal-only (matching `rs miri` and settled plans) or requires promoting it into daily `nightly.yml` / `just gate`.
  - Move `rattle_miri` to daily Nightly (signal, matching `rs miri`'s async model) and keep Rattle `--release` in Nightly + `just gate` (`release` queue + `weekly-release.yml`), while `snek prove` + debug nextest + Rust parity stay blocking in `just ci` (Recommended) - cuts 4-6 CPU-hours per Rattle PR while catching Miri within 24h and gating release builds before shipping
  - Move `rattle_miri` back to existing Weekly `suite-tests.yml` (signal-only, matching `nightly-batch.md` and `release-checks.md` without reversing them) and keep debug+release in `just ci` - saves 1.2-4.0 CPU-h/PR with zero plan override on Miri's tier
  - Keep both `rattle_miri` and `--release` blocking in `just ci` - retains immediate per-PR Miri and release checks at high CPU/queue cost
- Maintainer: How should `kani_*` (735+ CPU-s for `kani_kuic`; all 7 crates serially on `kio` edits) run? Note: `nightly-batch.md` (2026-12-24) placed `suite-kani.yml` in weekly signal-only and `weekly-release.yml` skips proofs (`just gate -proofs`); fast `verus_*` (~1s) and `agda` (<1s) stay blocking in `just ci`.
  - Trigger `kani_<crate>` in `just ci` only when a changed file holds `kani::proof` or `cfg(kani)` (across `src/` and `verify*/`) or edits `rs/manual.just`/`nix/kani.nix`, and run full `suite-kani.yml` daily in `nightly.yml` (updating `nightly-batch.md`) (Recommended) - catches proof-authoring breaks immediately across all 7 crates while removing 700-2,000+ CPU-s from routine `kio`/`kuic`/`moq-net` PRs and tightening full-suite feedback from weekly to daily
  - Trigger `kani_<crate>` in `just ci` only on proof-file edits, and keep full `suite-kani.yml` weekly in `weekly.yml` (preserving `nightly-batch.md`'s 2026-12-24 tier) - lowest CI compute cost, no override of `nightly-batch.md`
  - Keep all diff-scoped `kani_*` blocking in `just ci` - retains immediate per-PR Kani coverage at high CPU cost
- Maintainer: How should `rs_minimal` (56-274 CPU-s, 32 serial `cargo check` runs on a `kuic` PR, >90% in `--all-targets` on transitive dependents) run? Note: Nightly `Features (crates)` unifies features across the workspace and `Features (isolated)` omits crates like `moq-tokio` and `qmux`, so full per-crate `just rs minimal --all` must be added to Nightly `features.yml` (`isolated` shard) if narrowed or removed from `just ci`.
  - Narrow `rs_minimal` in `just ci` to `--lib` on directly seeded crates only, and add full `just rs minimal --all` to Nightly `features.yml` (without `workspace-hack`) + keep full `rs_minimal` in `just gate` (Recommended) - cuts ~90% of `rs_minimal` CPU per PR while still catching direct `--no-default-features` library breaks immediately and strengthening Nightly coverage for every crate (`moq-tokio`, `qmux`, etc.)
  - Remove `rs_minimal` from `just ci` completely, and add full `just rs minimal --all` to Nightly `features.yml` + `just gate` - saves 100% of per-PR `rs_minimal` CPU with 24h async + pre-release coverage
  - Keep current `rs_minimal` (`--lib` + `--all-targets` on all selected dependents) blocking in `just ci` - no gate change
- Maintainer: Move `dead_code` (`fallow`, ~35 CPU-s/JS PR) out of diff-scoped `just ci` (keeping it in `just gate` / `weekly-release.yml` + daily Nightly) and keep `biome` changed-file scoped under `CI_STRICT` unless `full=` inputs change (~34 CPU-s/JS PR)?
  - Move `dead_code` to Nightly + `just gate` and keep `biome` diff-scoped under `CI_STRICT` (Recommended) - saves ~65 CPU-s per JS PR while dead exports and cross-file Biome regressions still fail nightly and before release
  - Move `dead_code` to Nightly + `just gate` only, keep full-repo `biome` under `CI_STRICT` - preserves per-PR cross-file Biome checks
  - Keep both whole-repo in `just ci` - no gate change
- Maintainer: Update `AGENTS.md` Cross-Package Sync from `just test interop --all` to `just test interop --changed origin/main` (active bindings `rust,python,js,c,cpp`; full 9-client matrix including frozen `go,kt,swift` stays in Nightly `interop.yml`)?
  - Update `AGENTS.md` to `just test interop --changed origin/main` (Recommended) - aligns agent local testing with `#15029`'s frozen-binding policy and cuts 9-17 min `just test` runs
  - Keep `just test interop --all` in `AGENTS.md` - agents continue building frozen bindings locally on every wire/FFI/gateway PR

## Related

- [Scope just rattle-rust to changed crates, fix Rattle mbx cache misses, and stamp rust-miri](/quest/0.22.0/ci-rattle-scope-and-mbx-cache.md) - zero-weakening Rattle CPU fixes
- [Scope local just test interop to active bindings and diff-affected clients](/quest/0.22.0/ci-interop-active-default-and-scope.md) - implements the active-binding `--changed` selection
- [Every release candidate runs moq's release checks on Quest's stable queue](/quest/0.24/release-checks.md) - future `stable` `release-gate` tier (currently classifies Miri/Kani as signal-only)
- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - daily/weekly tier definitions (2026-12-24 trim)
- [moq-dev/moq#15027](https://github.com/moq-dev/moq/pull/15027) - added diff-scoped Verus, Kani, and Agda to `just ci`
- [moq-dev/moq#15028](https://github.com/moq-dev/moq/pull/15028) - added diff-scoped `rattle_miri` and `rs_minimal` to `just ci`
- [moq-dev/moq#15029](https://github.com/moq-dev/moq/pull/15029) - moved frozen Go/Kotlin/Swift binding checks to Nightly
