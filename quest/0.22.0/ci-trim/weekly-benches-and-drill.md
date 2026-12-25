# [S] Prune overlapped weekly paired benches, drill-sensitivity, and legacy lite-06 steady soak

## Goal

Remove weekly wall-clock Rust benchmark targets already counted deterministically by SwoleSim in `sh/rs/instructions.sh` and run remaining weekly benchmarks unpaired on hosted CI, delete the hand-rolled `drill-sensitivity` mutation-testing harness and its PR patch gate, and drop the legacy `lite-06` half of `test steady`.

Non-goals: changing `instructions.yml` or SwoleSim instruction counting, removing `moq-relay`'s `drills` integration tests themselves, dropping uncounted multi-threaded/I/O/stateful/JS/browser benchmarks, breaking `BENCH_BASE=origin/release just gh nightly <group>` manual backport pairing (`RELEASE.md:23`), or shrinking `test steady`'s 900 s / 300 s warm-up measurement window (`test/steady/README.md:92-94`).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ prune overlapping paired wall-clock benches (running kept benches unpaired on scheduled CI) and delete `drill-sensitivity` entirely (rejected: deleting only one; keeping both). Saves ~350+ job-min/wk, eliminates chronically red paired weekly benchmark jobs on noisy hosted VMs (12/19 failed in run `50650828222`), and stops `--fuzz=0` mutation patches from failing `rs/` PRs on refactors.

Changes:

1. **Overlapped weekly paired Rust benches** (`.github/workflows/suite-weekly.yml`, `sh/gh/nightly.sh`, `sh/gh/previous-nightly.sh`, `sh/gh/test-inventory.py`):
   - Remove from scheduled weekly wall-clock groups in `sh/gh/nightly.sh` **only** the 45 single-threaded no-I/O bench targets already listed in `sh/rs/instructions.sh:57-68` (`kio/{tasks,waiter}`, `moq-audio/bus`, `moq-auth/jwt`, `moq-json/{allocations,codec,table,window}`, `moq-mux` 11 targets, `moq-net` 20 targets, `kuic/{endpoint,receive,receive_bursts,sent_packets,streams,wire}`).
   - Keep **every** uncounted target (including `moq-net/{session,origin,routes,group,demand,publisher,memory,fill,rivals,standby,contended,parameters,ranges,refresh,path,edges}`, `kio/{task_capacity,channel,contended}`, `moq-relay/{auth,http_auth,http_idle,producer_tick}`, `moq-stats`, `moq-archive`, `moq-video`, `moq-msf`, `moq-gst`, `qmux`, `moq-auth/verify`, `moq-audio/{capture,batches}`, `kuic` uncounted targets, plus `rust-relay`, `rust-relay-burst`, `rust-relay-sim`, `rust-gateways`, `rust-uring`, `rust-test`, `rust-test-apps`, `bindings`, `swift-bench`, `js`, `bench-browser`) running **unpaired** on scheduled weekly CI (head-only trend recording to the benchmark site without compiling `BENCH_BASE` twice or running `Fail on paired regressions` on noisy hosted VMs).
   - Drop default `paired: true` / `previous-nightly` scheduling in `.github/workflows/suite-weekly.yml` (retiring `sh/gh/previous-nightly.sh` if nothing else calls it), while preserving `BENCH_BASE=<ref>` and the existing `just gh nightly <group>` group names in `sh/gh/nightly.sh` (and optional explicit `inputs.bench-base`) so manual/backport pairing continues working. Update `RELEASE.md:23` to note that bench-only backport comparisons pair the uncounted groups with `BENCH_BASE=origin/release just gh nightly <group>` and compare the 45 deterministic single-threaded targets with `just rs instructions compare origin/release`, and update the stale "Nightly still times them all" comment in `sh/rs/instructions.sh:54`.
   - Update `sh/gh/test-inventory.py` / `sh/gh/test-inventory.allow` so targets covered solely by `sh/rs/instructions.sh` remain recognized.
2. **Delete `drill-sensitivity`** (-27.5 m/wk + PR `module drill` friction):
   - Delete `test/drill/sensitivity.sh`, `test/drill/mutations/*.patch` (14 files), the `drill-sensitivity` recipe in `test/justfile`, the `test drill-sensitivity` entry in `.github/workflows/suite-tests.yml` (line 207), `module drill` in `sh/dispatch.sh` (line 304) + its `check:drill` case (`:592`), and stale references in `rs/kuic/src/sim/rules.rs:4`, `test/drill/README.md`, and `sh/gh/queue.test.ts:628` (if still present).
   - Keep `rs/moq-relay/tests/drills.rs`, `rs/kuic/src/sim/rules.rs` (including its inline `mod tests`), and `just test drill` intact.
3. **Drop `lite-06` half of `test steady`** (~54 m/wk cut from 108.2 m/wk):
   - In `test/steady/run.sh` (and `.github/workflows/suite-tests.yml:211-213`), drop the legacy `lite-06` run (`wire-compat` covers `lite-06` wire compatibility) while keeping `SECONDS_RUN=900` and the `300 s` warm-up intact (`test/steady/README.md:92-94` shows the import heap still climbs during the first 10 minutes, making 300-900 s the shortest valid window for the 32 B/group bound).
4. **Validation**: run `just ci` (`actionlint`, `zizmor`, `just gh check`, `just gh test`).

Public API: none. Wire: none.

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - updated weekly list
- [Trim brittle YAML-mirroring and shell-stub tooling meta-tests](/quest/0.22.0/ci-trim/tooling-meta-tests.md) - deletes `sh/gh/nightly.test.py` stub assertions
