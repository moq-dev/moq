# [M] Fix Features (isolated) 60-min timeout and Weekly 86-min benchmark timeouts

## Goal

Stop Nightly and Weekly CI jobs from burning hours only to time out and produce zero signal:
1. Fix `Nightly / Features (isolated)` (currently timing out and cancelled at **60.3 min**) so it completes cleanly in **<=20 min** on one runner by removing duplicate `cargo check` work and reducing serial Cargo startups.
2. Fix the 3 `Weekly` benchmark jobs timing out at **86.6 min** (`Rust shared bench targets`, `Relay session benchmarks`, `moq-net session benchmarks`, wasting **4.3+ GHA hrs/week**) so every benchmark group finishes within ~30-40 min.
3. Audit and fix the remaining multi-hour Weekly/Nightly waste: `Nightly / Tests (seeds)`'s 20+ min multi-pass `--release` rebuilds and 100% failure rate, `Weekly / reports / Audio quality` (61m fail), and `Weekly / tests / Tests (test steady --semantic)` (74m).

Non-goals: dropping feature-isolation coverage (`rs minimal --all`, `moq-mux` container features, `net-fuzz`, `wasm`); changing public APIs or wire formats; re-enabling paired weekly benchmarks.

## Plan

Decided 2027-01-02 (maintainer, `/quest-plan` for `kixel-ai/quest#3220` worth-it compute rule): ✅ fix the root causes behind the 60m `Features (isolated)` timeout, the 86.6m Weekly benchmark timeouts, and the highest-waste failing Nightly/Weekly suites rather than raising job timeouts or throwing more runners at broken workloads.

### Measured baseline (ClickHouse `v_workflow_jobs` & logs, 2026-12-31 to 2027-01-02)

- **`Nightly / features / Features (isolated)` (job `165089940978`, 60.3m CANCELLED)**:
  - `rs/justfile:272-292` runs `just rs minimal --all` (which runs `cargo check --no-default-features --lib` and `--all-targets` serially for every library crate with features), AND THEN runs a **duplicate** `cargo check --no-default-features --lib` loop for 9 crates (`kio`, `kixel-net`, `moq-net`, `moq-json`, `hang`, `moq-stats`, `moq-mux`, `moq-auth`, `moq-hls`) + 9 serial `cargo doc` + 8 serial `moq-mux` feature combos + 3 gateways + `quic-features` + `crypto-features` + `net-fuzz` + `wasm` (40+ serial Cargo invocations exceeding the 60-min timeout).
- **`Weekly / reports / Nightly` benchmark timeouts (2026-12-31 run, 3 jobs × 86.6m = 4.3 hrs wasted)**:
  - `Rust shared bench targets` (job `163836725616`, timed out at 85m on case `[8/239]`): `rs/moq-relay/benches/auth.rs::relay_auth_queue[256/16]` and `[256/256]` each took **22 minutes** (`121.0 s, 1452.4s`) because the multi-threaded benchmark ran 12 full 121s rounds under swole!
  - `Relay session benchmarks` (job `163836725705`, timed out at 85m on `[348/489]`): 489-cell Cartesian matrix in `rs/moq-relay/benches/session.rs` (`session_delivery_paced` across versions × relays × publishers × broadcasts × viewers).
  - `moq-net session benchmarks` (job `163836725645`, timed out at 85m on `[309/539]`): 539-cell matrix in `rs/moq-net/benches/session.rs`.
- **`Nightly / tests / Tests (seeds)` (job `165089940612`, 43.7m FAIL, 10/10 failures in 14d)**:
  - Performs 3 separate multi-minute `--release` builds (`10m 27s` + `6m 15s` + `3m 40s` = **20m+ compiling** on a 4-core runner) before failing on `moq-net::integration cache_oracle::*` (`371.7s`).
- **Other slow/failing Weekly jobs**: `Audio quality` (61.4m FAIL, job `163836724907`), `test steady --semantic` (74.0m, job `163836725103`), `rattle-rust asan, rattle-rust miri` (55.8m FAIL, job `163836725025`), `TLA+ (warm)` (46.2m, awaiting `quest/0.24/cache-routing/select.md` klaw replacement).

### Implementation steps

1. **Fix `Features (isolated)` (`rs/justfile`, `sh/rs/select.sh`)**:
   - Delete the redundant `cargo check --no-default-features --lib` loop in `rs/justfile:276-278` for crates already checked by `just rs minimal --all` (ensure clippy-driver enforcement is preserved cleanly in one pass rather than compiling twice).
   - Collapse the 9 per-crate `cargo doc --no-deps` runs into one or batched invocations where feature unification doesn't hide errors, and profile/optimize `just rs minimal --all` (e.g., avoid redundant `--lib` when `--all-targets` already covers `--lib` on crates with no self-enabling dev-dependencies, or run independent Cargo target dirs/checks efficiently within runner RAM).
   - Verify `just rs features isolated` completes well inside 20 min with zero coverage loss.
2. **Fix the 3 Weekly 86.6-min benchmark timeouts (`rs/moq-relay/benches/auth.rs`, `rs/moq-relay/benches/session.rs`, `rs/moq-net/benches/session.rs`, `bench/`)**:
   - Fix `rs/moq-relay/benches/auth.rs` (`relay_auth_queue`): diagnose why each sample takes ~121s (e.g., excessive batch size / setup or teardown stall per round under Tokio) and bring the entire `auth` bench under ~2–3 min total while preserving the scaling curve.
   - Prune redundant Cartesian grid cells in `rs/moq-relay/benches/session.rs` (489 cases) and `rs/moq-net/benches/session.rs` (539 cases), keeping representative low/mid/high scaling points and wire versions instead of sweeping every intermediate cross-product, so each Weekly bench group finishes in <=35 min.
3. **Eliminate redundant `--release` rebuilds in `Tests (seeds)` and triage failing Weekly hogs**:
   - Inspect `just test seed-smoke` + `just test cache-oracle` (`test/justfile`) to unify their Cargo feature/target flags into one shared `--release` build instead of 3 separate 4–10m builds (cutting ~10 min/night). If `cache_oracle`'s 10/10 failure is an underlying protocol/model bug not yet tracked in `#14495`, file it cleanly as a follow-up issue/quest rather than masking it.
   - Inspect the failing `Weekly / reports / Audio quality` (61m) and `rattle-rust asan, rattle-rust miri` (56m) logs: fix workflow/timeout/build-churn issues in scope, or file concise follow-up issues for genuine product bugs; check whether `test steady --semantic` (74m) has unnecessary duplicate builds or over-long warm-up that can be tightened without weakening leak detection.
4. **Verify**:
   - Report measured before/after runtimes for `just rs features isolated`, `rs/moq-relay/benches/auth.rs`, `rs/moq-relay/benches/session.rs`, `rs/moq-net/benches/session.rs`, and `just test seed-smoke` + `just test cache-oracle` build reuse.
   - Run `just gh check`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - downstream release-check speed target
- [Cut high-waste async CI compute in Nightly, Action smoke, and Cache](/quest/0.22.0/ci-cut-nightly-action-smoke-and-cache-waste.md) - sibling async compute trim
- [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) - 10-minute merge ceiling and worth-it compute vision update
