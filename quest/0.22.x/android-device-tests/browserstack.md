# [S] BrowserStack App Automate runs on complementary Android devices

## Goal

Run the shared `arm64-v8a` Android instrumentation APK pair on BrowserStack App Automate (nightly signal-only plus `workflow_dispatch`) against a small curated list of physical devices covering concrete OEM/SoC gaps verified missing from Firebase Test Lab's live catalog (such as Xiaomi/Redmi, Oppo/Vivo, OnePlus, or budget MediaTek models), surfacing JUnit results and failures through `alert.yml`. Non-goals: sweeping BrowserStack's full device catalog, gating PRs or the merge queue, or duplicating Firebase Test Lab's device matrix.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan`):

- ✅ Track BrowserStack App Automate as a separate follow-up quest reusing the exact same instrumentation APK pair via BrowserStack's Espresso REST API, gated on confirming a concrete OEM/SoC gap against Firebase Test Lab and activating the BrowserStack plan, so Firebase Test Lab is never blocked on BrowserStack (rejected: dropping BrowserStack from the plan up front).

Implementation guidance:

- **APK reuse:** download the shared `arm64-v8a` app and `androidTest` APK artifact built once per nightly run (matching [firebase-test-lab.md](/quest/0.22.x/android-device-tests/firebase-test-lab.md)) so BrowserStack runs the identical artifacts without duplicating Rust or Gradle builds, while keeping its credentials and pass/fail status independent of Test Lab.
- **REST runner script:** add a small runner script (e.g., `sh/gh/browserstack-android.py` with unit tests registered in `quest.toml`) that uploads both APKs (`/app-automate/espresso/v2/app` and `/app-automate/espresso/v2/test-suite`), starts a build (`/app-automate/espresso/v2/build`) against the checked-in list of confirmed non-Test-Lab physical devices, polls until completion, downloads session logs and JUnit XML on failure, and exits non-zero if any device fails.
- **Auth & workflow:** read `BROWSERSTACK_USERNAME` and `BROWSERSTACK_ACCESS_KEY` from a `main`-only GitHub Environment (mirrored in Bitwarden via `bws`, never exposed to PRs or forks). Wire the job as a reusable workflow called from `.github/workflows/nightly-signal.yml` and cover it in `alert.yml` + `just gh check`.
- **Verification:** run `workflow_dispatch` on `main` against the live BrowserStack device list and confirm both a green pass and loud failure reporting with captured logs.

Public API: none. Wire: none.

## Waiting

- Maintainer: Once Firebase Test Lab's live physical catalog (`gcloud firebase test android models list`) is inspected, should we proceed with BrowserStack App Automate for concrete missing OEMs/SoCs (e.g., Xiaomi/Redmi, Oppo/Vivo, OnePlus, or budget MediaTek handsets) or drop this quest if Test Lab already covers the needed matrix?
  - Proceed with named missing OEM/SoC models (Recommended) - activate BrowserStack App Automate, store `BROWSERSTACK_USERNAME` and `BROWSERSTACK_ACCESS_KEY` in `bws` and the `main`-only GitHub Environment, and list the target models in the Plan
  - Drop this quest - Firebase Test Lab's physical matrix already covers the target SoC vendors and OEMs

## Required

- [Android instrumentation test harness](/quest/0.22.x/android-device-tests/instrumentation-harness.md) - builds the app and `androidTest` APKs that BrowserStack executes

## Related

- [Firebase Test Lab nightly runs](/quest/0.22.x/android-device-tests/firebase-test-lab.md) - primary cloud farm whose live catalog establishes which OEM/SoC gaps BrowserStack fills and shares the nightly APK artifact
- [Nightly batches scoped to what changed](/quest/0.22.0/ci/nightly-batch.md) - reunifies signal-only suites and scopes inputs
