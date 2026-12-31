# [M] Scope queue-nvidia push triggers and fix weekly CI audits and timeouts

## Goal

Gate `.github/workflows/queue-nvidia.yml` `push` runs with a conservative
`on.push.paths:` superset so unrelated `main` landings never allocate the
`nixos` GPU runner, and diagnose and fix `.github/workflows/weekly.yml` and
`.github/workflows/suite-weekly.yml` audit failures and 60-minute benchmark,
coverage, and fuzz timeouts without weakening or quarantining correctness
suites.

Non-goals and verified exclusions (from `origin/main`):

- Exclude Nightly `Tests (seeds)` (`cache_oracle::a_racing_cache_stays_lawful`),
  already waived into [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)
  per [quest/0/README.md](/quest/0/README.md) and
  [#14947](https://github.com/moq-dev/moq/issues/14947).
- Exclude `interop.yml`, already fixed by
  [#15043](https://github.com/moq-dev/moq/pull/15043) (commit `72f9e22c39`).
- Do not quarantine or silence failing nightly correctness suites
  (`Tests (rs)`, `Tests (js)`, `Media (Firefox)`, `platform / Windows`,
  `platform / macOS`), and do not weaken
  `sh/gh/workflow-security.test.ts:45-78`.

## Plan

1. **Gate `.github/workflows/queue-nvidia.yml` `push` runs with a proven path superset**:
   - Add a conservative `on.push.paths:` superset to
     `.github/workflows/queue-nvidia.yml` covering every path that
     `sh/rs/select.sh:43` (`ALL` workspace triggers),
     `sh/rs/select.sh:234-241` (`nvidia` action triggers), `sh/rs/reads.sh`
     (external reads by `moq-video`, `moq-transcode`, or their transitive
     workspace dependencies), and transitive workspace dependencies of
     `moq-video` / `moq-transcode` can select: `rs/**`, `rattle/**`,
     `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/**`,
     `.config/**`, `clippy.toml`, `.rustfmt.toml`, `sh/local.sh`, `sh/local.ts`,
     `sh/rs/**`, `flake.nix`, `flake.lock`, `nix/**`,
     `.github/actions/rust-cache/**`, `.github/workflows/queue*.yml`, plus any
     external path reachable via `sh/rs/reads.sh` from `moq-video` or
     `moq-transcode`'s transitive crate closure.
   - Keep the in-job `just rs nvidia-affected "$BEFORE"` scope check for
     landings that pass the path filter so non-NVIDIA `rs/` changes still skip
     the GPU build, and preserve `Verify main ref` as `steps[0]`,
     `persist-credentials: false`, read-only `permissions: { contents: read }`,
     and no secrets or environments so `sh/gh/workflow-security.test.ts:45-78`
     continues to hold verbatim.
   - Add a mechanical test in `sh/gh/` (exercised by `just gh test` / `just gh check`)
     asserting that `queue-nvidia.yml`'s `on.push.paths:` admits every path
     pattern in `sh/rs/select.sh` that can trigger `nvidia` (`select.sh:43`,
     `select.sh:234-241`, `moq-video` / `moq-transcode`'s transitive workspace
     crate directories from `cargo metadata`, and any `sh/rs/reads.sh` inputs
     for those crates) while excluding unrelated paths such as `quest/README.md`
     and `doc/README.md`.

2. **Diagnose and fix `.github/workflows/weekly.yml` and `.github/workflows/suite-weekly.yml` failures and timeouts**:
   - Baseline from scheduled `weekly.yml` run
     [52146400616](https://github.com/moq-dev/moq/actions/runs/52146400616) (no
     concurrent dispatch):
     - **60-minute timeouts and mid-flight shutdowns**: `reports / Audio quality`,
       `reports / Nightly (Relay session benchmarks)`,
       `reports / Nightly (Rust shared bench targets)`,
       `reports / Nightly (moq-net session benchmarks)`,
       `reports / Nightly (Rust coverage)` (cancelled past 60m), and the
       `reports / Fuzz (*)` matrix jobs (killed after 10-55m with exit 143 /
       runner shutdown or timeout). Inspect logs and step timings against
       `suite-weekly.yml:27` (`timeout-minutes: 60`) and `suite-weekly.yml:204`
       (`timeout-minutes: 55`), identify whether uncached rebuilds, cache
       misses, runner preemptions, or oversized benchmark/fuzz/coverage legs are
       causing the overruns, and fix or split the offending legs cleanly without
       weakening assertions.
     - **Fast audit, coverage, miri, benchmark, and soak failures**: diagnose
       and fix `reports / Nightly (Audit)` (`just rs audit`),
       `reports / Nightly (JS audit)` (`just js audit`),
       `reports / Nightly (Go audit)` (`just go audit`),
       `reports / Nightly (Python audit)` (`just py audit`),
       `reports / Nightly (JS coverage)` (`just js coverage`),
       `tests / Tests (test soak)`, `tests / Tests (rs miri)`,
       `reports / Nightly (Rust benchmark tests)`,
       `reports / Nightly (Rust bench targets)`, and
       `reports / Nightly (JS benchmarks)`. If any audit, miri, or soak failure
       reveals an independent product bug outside CI scope, fix it or file a
       tracked follow-up issue rather than suppressing the check.
   - **Concurrency separation**: separate scheduled vs `workflow_dispatch`
     concurrency groups in `.github/workflows/weekly.yml:15-17` (for example,
     keying on `github.event_name` with bounded cancellation semantics so a
     manual dispatch cannot kill a scheduled weekly fan-out) if helpful, without
     conflicting with [nightly-batch.md](/quest/0.24/nightly-batch.md)'s future
     reunification of reusable suites.

3. **Verification**:
   - Run `just check` and `just gh check` / `just gh test` (confirming
     `actionlint`, `zizmor`, `sh/gh/workflow-security.test.ts`, and the new
     `queue-nvidia.yml` path-superset test pass).
   - Verify a no-op `main` push allocates no `nixos` GPU runner while a
     `moq-video` / `moq-transcode` / dependency / workflow change still admits
     `queue-nvidia.yml`.
   - Verify a representative `weekly.yml` fan-out (and local reproduction of the
     fixed audit, coverage, benchmark, soak, and fuzz commands) passes without
     60-minute timeouts or runner-shutdown cascades.

Public API: none. Wire: none.

## Closes

- [#15036](https://github.com/moq-dev/moq/issues/15036)

## Related

- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - future single-entry nightly and weekly batch reunification
- [NVIDIA tests run post-land on main and gate releases on real hardware](/quest/0.24/gpu-ci.md) - post-land NVIDIA scope and release-gate hardware promotion
