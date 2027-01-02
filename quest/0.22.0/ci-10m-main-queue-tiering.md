# [M] Cap main merges at 10 minutes by moving heavy strict checks async

## Goal

Enforce the 10-minute `main` merge ceiling (`kixel-ai/quest#3220`) and slash local agent `just ci` gate wait time (currently 76–84% of implementing/iterating wall time, 16.3 min avg / 51.6 min p90) by moving the remaining slow/expensive checks out of diff-scoped `just ci` and `main`'s merge queue into async Nightly + `release-gate` (`just gate` on `release` / `weekly-release.yml`, later `quest.toml` `release-gate`), while keeping every fast correctness check blocking on `main`.

Specifically:
- **`rattle-rust --release` and `live_cases` bench** move off `just ci` / `main` queue to Nightly and `just gate`; `main` keeps `just rattle` (`snek prove --check`) and `just rattle-rust` debug tests + `parity` agree tests.
- **Formal proofs (`verus_*`, `agda`, and proof-edit `kani_*`)** move off `just ci` / `main` queue (`pr=false`), staying runnable via `CHECK_MODULES=proofs` / explicit module picks and continuing to run in Nightly (`kio-verify`, `route-proof`), Weekly (`suite-kani.yml`), and `just gate`.
- **Additive-phase `api_diff`** moves off `just ci` / `main` queue (`pr=false`) so reopening `phase = "additive"` after `0.23.0` never re-introduces +25 min `main` merges; add `api-diff.yml` to `nightly.yml` (fast no-op while `phase != additive`) alongside `weekly-release.yml` and `release` queue's `API diff` step.
- **Heavy strict Rust side-lanes (`rs_cross`, `rs_send_depth`, `rs_doc`) and `just rs play` inside `test rs`** move off `just ci` / `main` queue to Nightly and `just gate`, ensuring full async coverage for `just rs send-depth` and all `just rs play` tests in Nightly (`features.yml` / `suite-tests.yml`).
- Add a mechanical **10-minute `main` merge budget** signal in `sh/dispatch.sh` and tighten `queue-build.yml`'s `main` timeout backstop from 80m.

Non-goals: reversing `quest/0.22.0/ci-gate-and-cache-hardening.md` (`#15288`) cache/selector hardening; dropping any check without keeping async + release-gate coverage; changing public APIs or wire formats.

## Plan

Decided 2027-01-02 (maintainer, `/quest-plan` for `kixel-ai/quest#3220` 10-minute merge ceiling): ✅ move all four remaining expensive `just ci` / `main`-queue categories (`rattle-rust --release`/bench, `verus_*`/`agda`/proof-edit `kani_*`, additive `api_diff`, and `just rs play` + `rs_cross`/`rs_send_depth`/`rs_doc`) async to Nightly + `release-gate`/`release` queue, keeping fast checks (`rs` lint+test, `rattle` debug + `snek prove`, `js`, `js_test`, active `py`/`c`/`cpp`, changed-file lints) blocking on `main` (rejected: keeping `verus_*`/`rs_cross`/`rs_send_depth`/`rs_doc` blocking on `main`; moving cold `snek prove --check` off `main`).

### Measured baseline (2027-01-01/02, post-#15230 & post-#15291)

- `Queue` on `public-linux-arm64`: 6.9 min avg, 16.4–19.8 min p90, 24.9 min max (15/66 runs >10 min).
- `check rattle` on `#15291` itself (job `165021558457`, 12.4m total): `snek prove --check` took ~2s (353 steps reused), while `just rattle-rust` took **575s wall / 5,385s CPU** compiling and testing both `debug` AND `--release` across 9 harnesses (e.g., `moq_host` 2m24s debug + 1m53s release; `lite08_cases` 1m15s + 1m14s + 33.5s test).
- `test rs` (job `164947147166`, 287s wall / 2,486s CPU): `sh/rs/select.sh:467` runs `just rs play` serially at the end of `test rs` on any `moq-cli`/`moq-video`/transitive PR, adding **58.7s compile** (`moq-cli --features play,openh264`) for 4.0s of tests + **35.0s compile** (`moq-video --features render`) for **11ms** of tests = **94s of serial recompilation**.
- Proofs in `main` queue: `check agda` took **243s** (job `164979154544`), `verus_*` **122s** serial (job `164928126470`), and proof-edit `kani_*` **504s** serial (`kani_kuic` 227s + `kani_kixel_net` 168s + ...).
- `api_diff`: `0s` only because `version.json` is `breaking`; `queue-build.yml` documents up to **+25 min** in `additive` phase (`Nightly / api-diff` avg 25.7m, max 32.2m).
- `rs_cross` (40–49s), `rs_send_depth` (41–46s), `rs_doc` (21–38s) burn ~800s CPU in parallel on queue and run **serially (+2.5–3 min)** in local `just ci` (`CHECK_PARALLEL_RUST=`).
- Local `host_gate_runs` (2d): 149 `just ci` runs averaged **16.3 min** (p90 **51.6 min**, max **112.6 min**), with dozens hitting the 55-min timeout (`exit=124`); `v_sessions` (7d) shows implementing agents spend **76%** and iterating agents **84%** of wall time in `quest gate`.

### Implementation steps

1. **Split `rattle-rust` debug vs release (`sh/rattle-rust.sh`, `sh/dispatch.d/rattle.sh`, `quest.toml`, `.github/workflows/suite-tests.yml`)**:
   - Add a `--debug` (or `debug` / `release`) mode to `sh/rattle-rust.sh` so diff-scoped `just ci` / `main` queue runs `just rattle` (`snek prove --check`) + debug `nextest` + `parity` agree tests, while `just gate` (`--all` on `release` / `weekly-release.yml`) and Nightly (`suite-tests.yml`) run `--release` + `live_cases` bench as well.
   - Ensure `rattle-rust` in Nightly runs `--release` + `live_cases` bench so LLVM/opt-level regressions in generated Rust still surface within 24h and block releases.
2. **Move `verus_*`, `agda`, and `kani_*` off `main` merges (`sh/dispatch.d/proofs.sh`, `quest.toml`)**:
   - Mark every proof module in `sh/dispatch.d/proofs.sh` `pr=false` so diff-scoped `just ci` and `main` queue skip them while `just gate` (`--all`) and explicit `CHECK_MODULES=proofs` / `CHECK_MODULES=<module>` still run them. (If `#15288` lands first, keep its selector/doc hardening for explicit/gate runs.)
   - Confirm Nightly already runs `kio-verify` (`just rs verify`) and `route-proof` (`just test route-proof`) and Weekly runs `suite-kani.yml`; update `quest.toml` proof tiers accordingly (`nightly` / `weekly`).
3. **Move additive-phase `api_diff` off `main` merges (`sh/dispatch.d/rust.sh`, `.github/workflows/nightly.yml`, `.github/workflows/queue-build.yml`)**:
   - Mark `api_diff` `pr=false` in `sh/dispatch.d/rust.sh` (still runnable via `CHECK_MODULES=api_diff` and `just api-diff`), and remove the `GH_TOKEN` / `target/api-diff` artifact plumbing from `main`'s `queue-build.yml` `Check` step while keeping `release`'s `API diff` step untouched.
   - Call `.github/workflows/api-diff.yml` from `.github/workflows/nightly.yml` (it exits early in ~10s while `phase != additive`, and catches additive breaks daily once `additive` reopens) alongside `weekly-release.yml`.
4. **Move `rs_cross`, `rs_send_depth`, `rs_doc`, and `just rs play` off `main` merges (`sh/dispatch.d/rust.sh`, `sh/rs/select.sh`, `rs/justfile`, `.github/workflows/suite-tests.yml`, `.github/workflows/features.yml`)**:
   - Mark `rs_cross`, `rs_send_depth`, and `rs_doc` `pr=false` in `sh/dispatch.d/rust.sh` (keeping them in `just gate` and explicit `CHECK_MODULES=...`).
   - Add `rs send-depth` to Nightly (`suite-tests.yml` `rs` batch or `features.yml`) since `git grep` shows Nightly did not previously invoke `just rs send-depth` outside `weekly-release.yml`'s `Gate`.
   - Remove `if wants '(moq-cli|moq-video)'; then just rs play` from `sh/rs/select.sh`'s `test` action (and `check-test` if appropriate) when diff-scoped, or run `just rs play` only under `--all` (`just gate`), and ensure Nightly `features.yml` (`crates` shard) runs the full `just rs play` tests (including `moq-cli --features play,openh264` non-integration tests and `moq-video --features render` unit tests, not only `integration::testsrc::` + `play::args::`).
5. **Enforce and monitor the 10-minute `main` merge ceiling (`sh/dispatch.sh`, `.github/workflows/queue-build.yml`, docs & tests)**:
   - Tighten `queue-build.yml`'s `main` job timeout from `80` to `25` minutes (leaving room for runner checkout/cold Nix while failing fast well below 80m; keep `release` at 170m until `release-checks-fast.md` lands).
   - Emit a visible warning (`::warning::` on GHA) in `sh/dispatch.sh`'s `report()` when a diff-scoped `ci` run exceeds `600s` wall time, naming the top slow modules so regressions above 10 min surface immediately.
   - Update `CONTRIBUTING.md`, `RELEASE.md`, `rs/AGENTS.md`, `rattle/README.md`, `sh/dispatch-query.test.py`, `sh/quest-tasks.test.py`, and `sh/rs/select.test.py`.

### Verification

- Run `just gh test`, `just gh check`, and `just ci` on representative diffs touching `rattle/`, `rs/moq-net/`, `rs/moq-cli/`, and `rs/kuic/`, verifying `just ci --query` / `sh/dispatch-query.test.py` excludes the moved checks on diff runs and includes all of them on `--all` (`just gate`) and explicit `CHECK_MODULES=...`.
- Confirm via negative-control tests in `sh/dispatch-query.test.py` and `sh/quest-tasks.test.py` that `--all` still selects every proof, `rattle-rust --release`, `rs_cross`, `rs_send_depth`, and `rs_doc`.
- After landing, check `v_workflow_jobs` for `Queue` (`public-linux-arm64`) and `host_gate_runs` for `just ci` to confirm `main` merges stay <=10 min.

Public API: none. Wire: none.

## Related

- [Consolidate rattle/moq_host test binaries and speed up rattle/lite08_cases tests](/quest/0.22.0/ci-rattle-harness-compile-speed.md) - cuts remaining debug Rattle wall time
- [Fix JS test load-average throttling, prune slow duplicate tests, and narrow tooling test fallbacks](/quest/0.22.0/ci-fast-js-tests-and-tooling-scope.md) - cuts remaining `js_test`, `test rs`, and `tooling` merge wall time
- [Harden CI proof selectors, persistent CMake/Rattle/xtask caches, and weekly schedule ordering](/quest/0.22.0/ci-gate-and-cache-hardening.md) - open PR #15288 touching `proofs.sh` and `rattle.sh`
- [Every release candidate runs moq's release checks on Quest's stable queue](/quest/0.24/release-checks.md) - target `stable` `release-gate` tier carrying these moved checks
- [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) - 10-minute merge ceiling and worth-it compute vision update
