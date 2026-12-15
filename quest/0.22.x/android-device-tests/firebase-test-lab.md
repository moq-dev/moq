# [M] Firebase Test Lab nightly runs on physical Android devices

## Goal

Run the shared Android instrumentation APK pair nightly (signal-only, plus `workflow_dispatch`) on Firebase Test Lab across a curated matrix of 6–8 physical Android devices spanning major SoC vendors (Qualcomm Snapdragon, Samsung Exynos, MediaTek, Google Tensor) and min/recent API levels, uploading JUnit XML and logcat diagnostics on failure and surfacing breakage via `alert.yml`. Non-goals: gating pull requests or the merge queue, sweeping thousands of devices, or reaching external relays over Test Lab's network.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan`):

- ✅ Nightly signal-only cadence on a curated 6–8 physical device matrix covering Qualcomm, Exynos, MediaTek, and Tensor from the oldest arm64 physical API level Test Lab offers (down to API 26) through recent API 34–35, gated on GCP startup credits (rejected: weekly-only cadence; gating PRs or the merge queue).

Implementation guidance:

- **APK build reuse:** build the `arm64-v8a` app and `androidTest` APKs once per nightly run in a GitHub-hosted `ubuntu-24.04` job using the instrumentation harness's `--no-run` / `--build-only` recipe and upload them as a workflow artifact, so Firebase Test Lab (and BrowserStack, if enabled) download identical artifacts without duplicating Rust or Gradle builds.
- **GCP auth (main-only):** authenticate from a dedicated `main`-only GitHub Environment using Workload Identity Federation (preferred over long-lived JSON keys; never exposed to PRs or forks, matching repository CI secret rules), with project/WIF config mirrored in Bitwarden via `bws`.
- **Curated device matrix:** check in a small device list (e.g., under `.github/` or `sh/gh/`) verified against `gcloud firebase test android models list` at implementation time so every model/version pair is physical, live, arm64, and spans Qualcomm, Exynos, MediaTek, and Tensor from the oldest available physical API level through recent releases. Invoke `gcloud firebase test android run --type instrumentation` with `--no-auto-google-login`, explicit per-device timeout, and GCS/artifact capture of JUnit XML + logcat on failure.
- **Workflow & alerts:** add a reusable workflow called from `.github/workflows/nightly-signal.yml` (and register it as a signal-only `batch`-tier suite scoped to Android/media/Kotlin inputs when [nightly-batch.md](/quest/0.22.0/ci/nightly-batch.md) reunifies callers). Cover the workflow in `alert.yml` and pass `just gh check`.
- **Verification:** run `workflow_dispatch` on `main` against the live Test Lab matrix and verify JUnit results pass on real vendor MediaCodec hardware, plus confirm a deliberately failing test fails the job and preserves diagnostics.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): Receive GCP startup credits, provision/select the GCP project with Firebase Test Lab enabled, and configure Workload Identity Federation (or service-account credentials) in a `main`-only GitHub Environment for `moq-dev/moq`. Check: credentials exist in the `main`-only GitHub Environment and `gcloud firebase test android models list` succeeds against the project.

## Required

- [Android instrumentation test harness](/quest/0.22.x/android-device-tests/instrumentation-harness.md) - builds the app and `androidTest` APKs that Firebase Test Lab executes

## Related

- [Nightly batches scoped to what changed](/quest/0.22.0/ci/nightly-batch.md) - reunifies signal-only suites and scopes inputs
- [BrowserStack App Automate](/quest/0.22.x/android-device-tests/browserstack.md) - complementary cloud farm reusing the exact same APKs
