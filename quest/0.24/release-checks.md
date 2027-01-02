# [L] Every release candidate runs moq's release checks on Quest's stable queue

## Goal

Nothing moq publishes ships until moq's release-gating suites pass on the exact commit that ships via Quest's shared `main`/`stable` flow (`quest test --tier release-gate --all` on `stable`'s `release-gate` queue), while moq keeps thin GitHub Actions publish wrappers (holding registry/npm OIDC tokens) and the `quest/0/` release blocker guard:

- **Quest `stable` queue (`quest.toml` `release-gate` tier)**: every `main -> stable` promotion and every `stable` backport runs `quest test --tier release-gate --all` on `stable`'s queue (reusing warm cached passes from `main`'s green nightly where cacheable, while running uncacheable platform/hardware legs) plus `api-diff` (`--deny` on backports, on release-plz PRs, and while `version.json` `phase = "additive"`). No PR into `main` waits on `release-gate` suites.
- **moq-owned GHA publish wrappers + `quest/0/` guard**: scheduled `stable` publishing (`release-plz` / registry / npm OIDC) and direct tag/dispatch publishers verify `stable` candidate evidence for the exact SHA being published (falling back to running the release-gate checks on a `main`-contained direct cut when absent) and run moq's `quest/0/` guard against current `main` (failing if `main`'s `quest/0/` holds anything besides `README.md`) right before writing any registry.

`release-gate.yml` is already gone ([moq-dev/moq#9760](https://github.com/moq-dev/moq/pull/9760)).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of `Maintainer:` waits): ✅ rewrite this quest around Quest's shared `stable` branch and `quest.toml` `release-gate` tiers - place all release-gating suites below (including `NVIDIA` once verified, released `wire-compat`, `api-diff`, and package dry-runs) into `quest.toml`'s `release-gate` tier (excluding Interop, Smoke, emulated legs, and weekly suites), and keep only thin GHA publish wrappers (registry/npm OIDC) + moq's `quest/0/` release guard (rejected: keeping a parallel moq-owned GHA `release-checks.yml` workflow alongside Quest's `stable` queue; dropping this quest until `kixel-ai/quest` lands).

Prior settled decisions carried forward:
- Decided 2026-11-22 (maintainer): ✅ release gates, never merge gates on `main` (rejected: milestone placement alone).
- Decided 2026-11-30 & 2026-12-01 (maintainer, [kixel-ai/quest#1154](https://github.com/kixel-ai/quest/pull/1154)): ✅ every `stable` candidate (promotions and backports alike) runs the release-gating suites before shipping; Interop never gates, weekly suites are signal-only, and emulated legs do not gate. Target ~20 minutes wall time via [release-checks-fast](/quest/0.24/release-checks-fast.md).
- Decided 2026-12-01 (maintainer, [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ moq adds no `RISK.md` `## Releases` section.
- Decided 2026-12-03 (maintainer, [moq-dev/moq#10311](https://github.com/moq-dev/moq/pull/10311#issuecomment-7367153433)): ✅ not a `0.22.0` cut blocker; tracks `kixel-ai/quest`'s `release-check-target` work.
- Decided 2026-12-15 (maintainer, `/quest-back` + `quest advise`): ✅ **Fast `main` + full `stable` gates** - keep `NVIDIA` (`just rs nvidia` on `nixos`'s `public-nvidia`) post-land on `push: [main]` with Discord `#alerts`, and make it a mandatory `release-gate` member once concurrent GPU load coexistence on `nixos` (`kixel.ai` nightly + CARLA demo container) is verified per [GPU CI](/quest/0.24/gpu-ci.md) (this quest does not wait on [GPU CI](/quest/0.24/gpu-ci.md) to land the rest of `release-gate`).
- Decided 2026-12-21 (maintainer): ✅ closed first GHA-only attempt [moq-dev/moq#10311](https://github.com/moq-dev/moq/pull/10311) to target Quest's shared `main`/`stable` flow; use the closed branch as reference for moq's `quest/0/` guard and publisher split.
- Decided 2026-12-26 (maintainer): ✅ Instructions (`instructions.yml`) is no longer a release-gate member and stays a `batch`-tier signal suite in [nightly batch](/quest/0.24/nightly-batch.md) (after `quest/0.24/batch-count.md` and `release-count.md` were dropped).
- Decided 2027-01-01 (maintainer, [CI tiers](https://github.com/moq-dev/moq/pull/15222)): ✅ Carry full Biome, fallow (`js dead-code`) and `rs minimal --all` (Features `isolated`, without the workspace-hack) into `release-gate`. Until this cutover the `release` queue's `just gate` still runs all Kani suites and Rattle Miri, and Weekly release's `just gate -proofs` still runs Rattle Miri. Exclude both weekly signals when porting Gate.
- Decided 2027-01-02 (maintainer, `/quest-plan` for [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) 10-minute merge ceiling): ✅ Carry `rattle-rust --release` + `live_cases` bench, `verus_*`, `agda`, `rs_cross`, `rs_send_depth`, `rs_doc`, `just rs play`, and additive-phase `api_diff` into `release-gate` (and keep them in `just gate` / Nightly until `release-gate` lands) as they move off `main`'s merge queue in [ci-10m-main-queue-tiering.md](/quest/0.22.0/ci-10m-main-queue-tiering.md).

### Split between Quest's `stable` `release-gate` tier and moq's GHA publishers

**In `quest.toml` `release-gate` tier (run by Quest's `stable` queue via `quest test --tier release-gate --all`):**

Membership rule: **every suite currently run by Nightly and Weekly release** (`.github/workflows/nightly.yml`, `weekly-release.yml`, `suite-tests.yml`, `platform.yml`, `ts.yml`, `video.yml`, `api-diff.yml`, released `wire-compat`, and all release dry-runs, plus `NVIDIA` once verified per [GPU CI](/quest/0.24/gpu-ci.md)) **minus the explicit exclusions below** - reconcile against the live workflows when implementing so no currently-gating suite is dropped. Current members include:

- `gate`, `features` (parallel shards), and every non-weekly `suite-tests.yml` lane: doctest, multicast, quic-sim, quic-stress, render-sw, rung-disable, sweep, tsan, `c sanitize` and `cpp sanitize` (ASan, LSan, UBSan on `c/moq` and `cpp/moq`), uring, v4l2, audio-devices, cli-export, hls-conformance, drain, drill impaired, json-properties, qmux, resume-model, `test resume-reader`, `test cache-oracle`, `test hang-fuzz`, `test hls-player`, `rs watch-shaped`, `rs audio-sweep`, route-race, route-sweep, `gh test-integration`, and `js worklet-matrix`.
- Native platform and media legs: macOS (`platform` + `priming-macos`), Windows, Linux ARM64, X11, C, C++, Android's build (compile only), libmoq C fixtures, BBB rendition alignment, Firefox player media lane, `test whip-whep`, Agda route proof, and Verus proofs (`just rs verify`).
- `NVIDIA` (`just rs nvidia` on `public-nvidia`), promoted into `release-gate` once [GPU CI](/quest/0.24/gpu-ci.md) verifies concurrent GPU load coexistence on `nixos`.
- `api-diff` (`--deny` on backports and release-plz PRs, and on promotions while `version.json` `phase = "additive"`), TS, and Video.
- Released wire compatibility (`just test wire-compat`, split out from `interop.yml` so wire compatibility against moq's own published releases gates without pulling in third-party Interop).
- All release package dry-runs: Release FFI (Shared `moq-ffi`, Go, Kotlin, Swift, C++ native input), Release Py FFI, Release JS, Release Swift Lib, libmoq, Release C, Release Cpp, `moq-relay`, `moq-cli`, `moq-gst`, Docker, `moq.sh`, and `rs uring` (Dart dry runs dropped in [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332); Release Kotlin lib covered by Release FFI's Kotlin wrapper dry-run).

**Excluded from `release-gate` (`release_gate = false` / `weekly` / signal-only):**

- Interop, `quic-interop`, and `ietf-conformance`: Interop never gates.
- Smoke: tests already-published registries and other implementations.
- Emulated legs: `android / Android emulator` (KVM x86_64 AVD) and `runner-vm / check` (NixOS qemu VM test).
- Weekly/batch signal-only suites in [nightly batch](/quest/0.24/nightly-batch.md): TLA+, Audio quality, Kani, Miri (including `rattle-rust miri`), fuzz, benches and Benchmark site, `test route-bench`, `test steady`, Rust/JS coverage, mesh replays, Instructions (`batch` tier), shipping sizes, and OSS scanner build (`cache.yml`).

**Kept by moq in GitHub Actions (strictly for publishing + `quest/0/` guard):**

- **Branch alignment (`release` vs `stable`)**: keep whichever release branch name moq uses when this quest lands (`stable` once Quest's `main`/`stable` promotion contract renames `release`, or `release` until then). When renaming or wiring `stable`, update the branch rulesets, every push-triggered publisher's branch trigger (e.g. `release-rs.yml`, `release-js.yml`, `release-py.yml`, `release-kt-lib.yml`, `moq-sh.yml`), and `RELEASE.md` together so cuts never merge into or publish from an ungated branch.
- **moq's `quest/0/` release blocker guard** (since `kixel-ai/quest#1394` dropped `quest check --release`): a lightweight hosted check that fetches `main` and fails, naming each file, while `main`'s `quest/0/` holds anything besides `README.md`. Runs on every release-branch candidate and right before every publisher writes to a registry.
- **Thin GHA publish wrappers (all publishers, no exceptions)**: cover **every** tag-triggered publisher (e.g. `docker.yml`, `libmoq.yml`, `moq-cli.yml`, `moq-gst.yml`, `moq-relay.yml`, `release-c.yml`, `release-cpp.yml`, `release-nix.yml`, `release-py-ffi.yml`, `release-shared-ffi.yml`, `release-kt-ffi.yml`, `release-go-ffi.yml`, `release-swift-ffi.yml`, `release-go.yml`, `release-swift-lib.yml`, `release-brew.yml`, `release-winget.yml`), **every** publisher triggered on a push to the release branch (`stable`/`release`, e.g. `release-rs.yml`, `release-js.yml`, `release-py.yml`, `release-kt-lib.yml`, `moq-sh.yml`), and **every** release workflow's `workflow_dispatch`. Keep registry/npm OIDC credentials strictly inside publish-only workflows; preserve each wrapper's dry-run-only branch dispatch behavior; verify passing release-branch (`stable`/`release`) queue evidence on the exact SHA being published (allowing direct cuts without queue evidence only when `main` contains that SHA, after running release-gate checks by calling the multi-host reusable workflow that runs the tier for the release branch's queue, `queue-build.yml`, on that SHA, never on the wrapper's own runner and never through a second moq workflow, while refusing any commit neither contained in `main` nor backed by passing queue evidence); run the `quest/0/` guard against current `main` as the final check before publishing; and keep `release-py.yml`'s `workflow_run` trigger and `Release FFI` -> Go/Swift publish sequencing intact.
- **Security tests & docs**: add the `quest/0/` guard and publisher evidence/secret/permission invariants to `sh/gh/workflow-security.test.ts` (asserting every workflow that writes a registry or release enforces the evidence check and `quest/0/` guard), and update `RELEASE.md` to reference `stable`'s `release-gate` tier and thin GHA publishers instead of manual `just gate`/`just api-diff`/`platform.yml` checklists.

Validation:
- Verify `quest test --tier release-gate --all` covers every Nightly and Weekly release gating suite (minus the explicit exclusions above: Interop, Smoke, emulated legs, and weekly/batch signal suites).
- Verify a promotion and a backport into `stable` (or `release`) land only after `release-gate` and the `quest/0/` guard pass (and a backport or release-plz PR breaking public API fails `api-diff --deny`).
- Verify a direct cut of a `main`-contained commit without queue evidence runs every `release-gate` member on its own host, macOS and Windows included, and publishes nothing when one fails or is skipped.
- Verify a tag or re-dispatch on a promotion merge commit, backport, or release-plz commit with passing queue evidence publishes on that evidence without rerunning release-gate checks.
- Verify a candidate or publish wrapper fails while `main`'s `quest/0/` holds a quest besides `README.md`, and a direct dispatch on a commit neither contained in `main` nor backed by passing release-branch queue evidence fails before reaching any self-hosted runner or registry write.
- Verify `just gh check` (`sh/gh/workflow-security.test.ts` and `actionlint`) passes with no reusable-workflow cycles and no ungated publish workflow.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: `quest/m0/ci/release-check-target.md` lands (`stable`'s `release-gate` merge queue); check it is deleted on kixel-ai/quest's main

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - shards and caches what this runs
- [Nightly batches scoped to what changed](/quest/0.24/nightly-batch.md) - calls the same suites as signal
- [NVIDIA tests run post-land on main and gate releases on real hardware](/quest/0.24/gpu-ci.md) - verifies concurrent GPU load coexistence on `nixos` before NVIDIA becomes a mandatory `release` gate
