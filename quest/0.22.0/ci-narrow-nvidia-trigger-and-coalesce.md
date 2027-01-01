# [S] Narrow queue-nvidia.yml push paths to moq-video/moq-transcode closure

## Goal

Cut ~34% of unnecessary `NVIDIA / Tests` workflow runs on the single self-hosted `public-nvidia` GPU host (`nixos`) - currently the #3 CI job repo-wide at **483 runs / 7.1h in 7 days** (replaying on 1,653 recent `main` commits drops admitted pushes from 1,134 to ~750) - and speed up remaining no-op scope checks with zero loss of NVIDIA test coverage:

1. **Narrow `.github/workflows/queue-nvidia.yml` `on.push.paths` to `sh/rs/select.sh`'s exact closure:** Replace the overly broad `rs/**`, `rattle/**`, and `test/**` globs (which trigger `public-nvidia` on every Rattle, `moq-auth`, `moq-relay`, `moq-hls`, and unrelated crate PR, burning ~18-20s of checkout + `nix develop` just to print `affected=false`) with the exact Cargo dependency closure `sh/rs/select.sh` follows for `moq-video` + `moq-transcode` (normal and build edges transitively, plus direct dev-dependencies of `moq-video` and `moq-transcode`, excluding transitive dev-dependencies such as `moq-audio -> moq-hls`) plus their `sh/rs/reads.sh` external paths and root build/workflow files.
2. **Avoid full `nix develop` in `queue-nvidia.yml`:** Run `NVIDIA test scope` (`just rs nvidia-affected`) and `NVIDIA tests` (`just rs nvidia`) under the narrower `.#rs` dev shell (or avoid entering Nix at all when `Cargo.toml`/`Cargo.lock` did not change) instead of realizing/entering the full default dev shell on every push.

Non-goals: weakening NVIDIA test coverage on any `moq-video`, `moq-transcode`, or direct/transitive normal+build dependency (such as `moq-mux`, `moq-audio`, `hang`, `moq-net`, `kio`) change; moving `NVIDIA` into `release-gate` (tracked in [GPU CI](/quest/0.24/gpu-ci.md) and [release checks](/quest/0.24/release-checks.md)); adding `cancel-in-progress: true` without tracking the last-tested green SHA (which could silently skip an `affected=true` commit superseded by a non-affecting `Cargo.lock` push).

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): ClickHouse telemetry recorded 483 `NVIDIA / Tests` runs (7.1h, avg 53s) in 7 days; inspecting recent runs (`53167229724`, `53109687352`, `53094710128`, `53087507868`) shows no-op runs spending 17-20s on checkout + full `nix develop --command just rs nvidia-affected` only to skip with `affected=false`. Replaying `sh/rs/select.sh`'s exact closure over 1,653 recent `main` commits drops admitted runs from 1,134 to ~750 (~34% fewer runner wakeups, ~160 fewer/week) while still admitting every crate that can affect `moq-video` or `moq-transcode` tests.

### Steps

1. **Align `sh/gh/queue-nvidia-paths.test.ts` closure with `sh/rs/select.sh`:**
   - Update `sh/gh/queue-nvidia-paths.test.ts:38-50` so its workspace closure follows normal and build dependencies transitively from `["moq-video", "moq-transcode"]` plus direct `dev` dependencies of `moq-video` and `moq-transcode` only (matching `sh/rs/select.sh:172-194`, which does not walk transitive dev-dependencies such as `moq-video -> moq-audio -> dev:moq-hls`).
   - Remove the artificial `rs/__selector_probe__` and `rattle/__selector_probe__` probes (`sh/gh/queue-nvidia-paths.test.ts:60-61`) while keeping all derived closure probes, all `sh/rs/reads.sh` external read probes for crates in that closure, and all root selector probes.
   - Add negative-control assertions confirming unrelated crates outside the closure (`rattle/moq_host/src/lib.rt`, `rs/moq-auth/src/lib.rs`, `rs/moq-hls/src/lib.rs`) are NOT admitted by `queue-nvidia.yml` `on.push.paths`, while direct/transitive normal deps (`rs/moq-mux/src/lib.rs`, `rs/moq-audio/src/lib.rs`) ARE admitted and any newly added dependency fails the test until added to `paths:`.
2. **Narrow `on.push.paths` in `.github/workflows/queue-nvidia.yml`:**
   - Replace `rs/**`, `rattle/**`, and broad `test/**` / `vectors/**` globs with the exact crate directories in that closure, their `sh/rs/reads.sh` external paths, and shared root/build inputs (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/**`, `.config/**`, `clippy.toml`, `.rustfmt.toml`, `sh/local.sh`, `sh/local.ts`, `sh/rs/**`, `flake.nix`, `flake.lock`, `nix/**`, `.github/actions/rust-cache/**`, `.github/workflows/queue*.yml`).
3. **Switch `queue-nvidia.yml` from full `nix develop` to `.#rs`:**
   - Replace `nix develop --command` in both `NVIDIA test scope` (`just rs nvidia-affected`) and `NVIDIA tests` (`just rs nvidia`) with `nix develop .#rs --command` (verifying `sh/rs/nvidia.sh` needs nothing outside `.#rs`: `cargo`, `nextest`, `jq`, and `nix build nixpkgs#vulkan-loader` are all present in `.#rs` + host Nix).
4. **Tests & verification:**
   - Run `bun test ./sh/gh/queue-nvidia-paths.test.ts`, `bun test ./sh/gh/workflow-security.test.ts`, `actionlint`, `zizmor --offline --quiet .github`, and `just gh check`.
   - Record before/after admitted crate count and verify the first post-merge `NVIDIA` run on `main`.

Public API: none. Wire: none.

## Related

- [NVIDIA tests run post-land on main and gate releases on real hardware](/quest/0.24/gpu-ci.md) - `public-nvidia` runner and release-gate plan
- [Scope check gh to diff-affected invariants, batch select.test.py, and cache sh/xtask](/quest/0.22.0/ci-scope-gh-check-and-xtask.md) - also references `sh/gh/queue-nvidia-paths.test.ts`
- [moq-dev/moq#15055](https://github.com/moq-dev/moq/pull/15055) - initial `queue-nvidia.yml` push path filter
