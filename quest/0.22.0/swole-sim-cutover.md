# [S] Follow swole's SwoleSim cutover and drop Valgrind workarounds

## Goal

Bump moq's `swole` flake and Cargo pin past [kixel-ai/swole#343](https://github.com/kixel-ai/swole/pull/343) (SwoleSim cutover), switch `bench/kuic.py`'s per-function attribution from `swole#valgrind` + `callgrind_annotate` to `swole inspect`, drop `VALGRIND_BUG_494162=1` from `sh/rs/instructions.sh` and `bench/kuic.py`, and update `sh/rs/instructions.sh`, `.github/workflows/instructions.yml`, and `bench/README.md` to describe SwoleSim.

Non-goals: changing the 44 counted targets in `sh/rs/instructions.sh` (all stay once swole's epoll support lands) or modifying `sh/gh/bench-report.py` (which reads bench report schema 3, unchanged by the sim schema bump).

## Plan

Decided 2026-12-12 (maintainer, `/quest-run`, [moq-dev/moq#11436](https://github.com/moq-dev/moq/issues/11436)): ✅ follow swole's SwoleSim cutover once `kixel-ai/swole#343` and swole's epoll support land.

Guidance:

- **Pin bump.** Update `flake.lock`'s `swole` input and `Cargo.toml` / `Cargo.lock`'s `swole` git rev to the same commit past `kixel-ai/swole#343` (regenerating `rs/Cargo.nix` via `just rs cargo-nix` if needed), and update the `swole` input comment in `flake.nix` to reference SwoleSim instead of Valgrind.
- **`bench/kuic.py`.** Replace `callgrind()` (which runs `nix run --inputs-from ROOT swole#valgrind -- --tool=callgrind` and `callgrind_annotate`, both deleted by `kixel-ai/swole#343`) with `swole inspect` per-function attribution, and drop `VALGRIND_BUG_494162="1"` from the build environment. Update `bench/kuic.test.py` (and `quest/0.22.0/kuic-perf/README.md` if it still has a `VALGRIND_BUG_494162=1` command snippet).
- **`sh/rs/instructions.sh` and `.github/workflows/instructions.yml`.** Drop `export VALGRIND_BUG_494162=1` from `sh/rs/instructions.sh` (SwoleSim exposes host ADX, so `rind` no longer needs the workaround) and update comments ("Valgrind through swole", Valgrind log path) to describe SwoleSim. Keep all 44 counted targets, including the three tokio-backed targets (`moq-mux containers`, `moq-mux export`, `moq-net auth`).
- **`bench/README.md`.** Update the "Instruction counts" Valgrind paragraphs (sim backend, fingerprint components, cycle model) to describe SwoleSim, noting that the first count under SwoleSim starts new series because the backend enters the fingerprint.
- **Report schemas.** `swole sim --report` moves to `schema_version: 3` (`skipped_by_valgrind` -> `skipped_by_sim`) and `swole doctor` moves to `schema_version: 2` (`valgrind_cpu_features` -> `sim_cpu_features`); confirm no moq script reads the removed field names.
- **Verification.** Run `just rs instructions fingerprint`, a focused `just rs instructions run --benchmarks ...` covering at least one tokio-backed target (`moq-mux containers`, `moq-mux export`, or `moq-net auth`), `bench/kuic.test.py`, and `just ci`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: [kixel-ai/swole#343](https://github.com/kixel-ai/swole/pull/343) merges (SwoleSim cutover deleting `swole#valgrind`) and [quest/m1/swole-sim/epoll.md](https://github.com/kixel-ai/swole/blob/main/quest/m1/swole-sim/epoll.md) finishes (epoll syscall support so `moq-mux containers`, `moq-mux export`, and `moq-net auth` run under SwoleSim). Check that #343 is merged and `quest/m1/swole-sim/epoll.md` is deleted on `kixel-ai/swole`'s `main`.

## Closes

- [#11436](https://github.com/moq-dev/moq/issues/11436)
