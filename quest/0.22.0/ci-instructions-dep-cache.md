# [S] Cache target/instructions dependencies in nightly instructions.yml

## Goal

Cut `Instructions / Instructions` hosted x86-64 CI compile burn (`ubuntu-24.04`: **7 runs / 5.4h in 7 days, avg 46 min/run**, of which ~17 min/run is cold Cargo compilation because `sh/rs/instructions.sh:34` sets `MBX_DISABLE=1` and `CARGO_INCREMENTAL=0`) by ~10-15 min/run (~1.2-1.8h/week) with bit-identical SwoleSim instruction counts:

1. **Cache `target/instructions` via `actions/cache` with restore-key fallback:** Persist Cargo artifacts in `target/instructions` across daily runs (keyed on `Cargo.lock`, `flake.lock`, `rust-toolchain.toml`, and `.cargo/config.toml`, with a `restore-keys` prefix fallback so frequent `Cargo.lock` / `flake.lock` churn still reuses unchanged third-party crates rather than rebuilding all ~17 min from scratch).
2. **Keep `MBX_DISABLE=1` and `CARGO_INCREMENTAL=0` intact and prove determinism:** Verify bit-identical instruction counts (`just rs instructions compare`) between a cold `target/instructions` build and a cached-target rebuild so Kixel Quest series stay uncorrupted.

Non-goals: diff-scoping daily `instructions.yml` by crate (main's first-parent history from 2026-12-18 to 2027-01-01 touched `moq-net`, `moq-mux`, `moq-json`, `moq-audio`, `moq-auth`, and `kuic` on 15/15 days and `Cargo.lock`/`flake.lock` on 13/15 days, so per-crate diff scoping would save negligible time while adding selector complexity); enabling `mbx` or `CARGO_INCREMENTAL=1`; moving `instructions.yml` off `ubuntu-24.04` (which would change SwoleSim's hardware-class fingerprint); changing Kixel Quest's bisect `workflow_dispatch`.

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): `Instructions / Instructions` is the #6 CI job repo-wide (5.4h/week on `ubuntu-24.04`). Because `Cargo.lock` or `flake.lock` moves on most days, the cache must use a `restore-keys` fallback and bound stale artifact growth (pruning old fingerprint files or scoping saved subdirectories) so cache hits stay high even across lockfile bumps.

### Steps

1. **Add bounded `target/instructions` caching in `.github/workflows/instructions.yml`:**
   - Add `actions/cache` for `target/instructions` keyed on `instructions-v1-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('Cargo.lock', 'flake.lock', 'rust-toolchain.toml', '.cargo/config.toml') }}` with `restore-keys: instructions-v1-${{ runner.os }}-${{ runner.arch }}-` (saving on `refs/heads/main` scheduled/dispatch runs, read-only on `kixel-bisect/*` branches).
   - Keep `MBX_DISABLE=1` and `CARGO_INCREMENTAL=0` in `sh/rs/instructions.sh:34-35` untouched.
   - Before cache save, prune stale `target/instructions/release/deps` / `build` artifacts from older lockfiles (e.g. removing files untouched by the current build or older than one run) so the cache stays well inside GitHub Actions' cache size budget and avoids bloating save/restore time.
2. **Verify bit-identical determinism and measure savings:**
   - Run one benchmark target cold and warm with a restored `target/instructions` cache (using `just rs instructions compare` or comparing `metrics.json` outputs) and assert zero instruction-count delta.
   - Measure cold vs restored `target/instructions` compile wall/CPU time on `ubuntu-24.04` (both exact-key hit and post-`Cargo.lock`-bump restore-key fallback) and record the measured savings in `## Validation`.
   - Run `just gh check` and `just gh test`.

Public API: none. Wire: none.

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - workflow-level nightly batching
- [moq-dev/moq#10141](https://github.com/moq-dev/moq/pull/10141) - `instructions.yml` baseline setup
