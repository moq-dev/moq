# [M] Split nightly.yml into release-gating Nightly and signal/weekly workflows

## Goal

`.github/workflows/nightly.yml` runs strictly the release-check members listed in [release checks](/quest/0.22.0/ci/release-checks.md) (zero-tolerance green signal on `main`), while signal-only suites move out into thin caller workflows preserving [nightly batch](/quest/0.22.0/ci/nightly-batch.md)'s settled cadences (daily `nightly-signal.yml` for signal-only `batch`-tier suites and weekly `weekly.yml` for `weekly`-tier suites), without waiting on `kixel-ai/quest`'s `nightly-batch` or `release-check-target`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan` on aggressive Nightly/CI fixing): ✅ split `nightly.yml` now into release-gating `nightly.yml` (strict green) and separate signal/weekly workflows, aligning [PR #10311](https://github.com/moq-dev/moq/pull/10311) (rejected: keeping `nightly.yml` as one 198-job monolith until `kixel-ai/quest`'s `nightly-batch` and PR #10311 land). This is an interim stage ahead of [nightly batch](/quest/0.22.0/ci/nightly-batch.md), which will reunify the reusable suites under one 6-hour scoped entry workflow once `kixel-ai/quest`'s shared batch step ships.

Why: Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) had 30 failed jobs, 15 of which were signal-only (`8` benchmarks, `5` `quic-interop` peers, `2` audits), burying release-gating regressions under 0%-green alarm fatigue.

Split boundary (matching [release checks](/quest/0.22.0/ci/release-checks.md) and [nightly batch](/quest/0.22.0/ci/nightly-batch.md)'s settled tiers without dropping any daily `batch`-tier suite to weekly):
- **Reusable suites (avoid moving job definitions twice):** extract the mixed `Nightly` and `Tests` matrices (`.github/workflows/nightly.yml:146,451`) into reusable workflows (`workflow_call`), as [nightly batch](/quest/0.22.0/ci/nightly-batch.md) and [PR #10311](https://github.com/moq-dev/moq/pull/10311) already plan, so the temporary signal/weekly workflows stay thin callers that `nightly-batch` can reuse directly.
- **Keep in `.github/workflows/nightly.yml` (daily schedule, strictly release-check members from [release checks](/quest/0.22.0/ci/release-checks.md)):** `Gate`, `features`, non-weekly `Tests` lanes, `platform` (macOS + Windows), `x11`, `c`, `cpp`, `android` build (non-emulated), `libmoq C fixtures`, `BBB rendition alignment`, `Media (firefox player)`, `route-proof` (Agda), `kio-verify` (Verus), `api-diff`, and the release dry runs (`Release FFI`, `Release Py FFI`, `Release JS`, `Release Swift Lib`, `Release Kotlin lib`, `libmoq`, `Release C`, `Release Cpp`, `moq-relay`, `moq-cli`, `moq-gst`, `Docker`, `moq.sh`, `rs uring`).
- **Move to `.github/workflows/nightly-signal.yml` (daily schedule, signal-only `batch`-tier suites):** `quic-interop`, `ietf-conformance`, `oss-scanner`, `android` emulator, `runner-vm`, and `kani` (signal-only verification, not a `release-checks.md` member).
- **Shipping sizes (`sizes`) without duplicating macOS/Windows dry runs:** trigger `sizes` on `workflow_run` of `nightly.yml` (passing `github.event.workflow_run.id` to `just gh size-nightly size-report` so it reads the release artifacts `nightly.yml` already built without re-running release dry runs or turning `nightly.yml` red on size growth).
- **Move to `.github/workflows/weekly.yml` (weekly schedule, `weekly`-tier suites):** paired Rust/JS/binding/browser benchmarks and `benchmark-site` (decouple `benchmark-site` from `needs: [sizes]` in the same run so it publishes benches and `video-quality` independently, reading the newest `bench-size` artifact if present), audits (`Audit`, `JS audit`, `Go audit`, `Python audit`), `tla`, `miri` / `miri-seeds`, `fuzz`, `Rust coverage` and `JS coverage`, `audio-quality`, `video-quality`, `Mesh replay (4/6 relays)`, and weekly `Tests` lanes (`test route-bench`, `test steady`, `test drill-sensitivity`).

Implementation details:
- Keep `workflow_dispatch` on each split workflow (preserving `bench-base` on `weekly.yml`).
- Update `sh/gh/previous-nightly.sh` so paired benchmarks look up the newest completed run of `weekly.yml` that actually ran the paired bench group (falling back to historical `nightly.yml` runs on the first run after the split so the transition has a valid baseline).
- Update `.github/workflows/alert.yml` and `sh/gh/alert.sh` (`just gh check`) so every new scheduled/workflow_run workflow is watched, and verify `actionlint`, `zizmor`, `alert.sh check-coverage`, and workflow unit tests pass.

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - defines the release-check membership this split enforces
- [Nightly batches scoped to what changed](/quest/0.22.0/ci/nightly-batch.md) - long-term scoped batching that reunifies these reusable suites
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - tracks every release-check Nightly member staying green
