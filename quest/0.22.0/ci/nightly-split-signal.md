# [M] Split nightly.yml into release-gating Nightly and weekly/signal workflow

## Goal

`.github/workflows/nightly.yml` runs strictly the release-check members (zero-tolerance green signal on `main`), while slow and signal-only suites move into a separate scheduled workflow (`.github/workflows/weekly.yml` or `nightly-signal.yml`) immediately, without waiting on `kixel-ai/quest`'s `nightly-batch` or `release-check-target`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan` on aggressive Nightly/CI fixing): ✅ split `nightly.yml` now into release-gating `nightly.yml` (strict green) and a separate weekly/signal workflow, aligning [PR #10311](https://github.com/moq-dev/moq/pull/10311) (rejected: keeping `nightly.yml` as one 198-job monolith until `kixel-ai/quest`'s `nightly-batch` and PR #10311 land).

Why: Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) had 30 failed jobs, 15 of which were signal-only (`8` benchmarks, `5` `quic-interop` peers, `2` audits), burying release-gating regressions under 0%-green alarm fatigue.

Split boundary (matching [release checks](/quest/0.22.0/ci/release-checks.md) and [nightly batch](/quest/0.22.0/ci/nightly-batch.md)'s settled tiers):
- **Keep in `nightly.yml` (daily schedule, release-gating members only):** `Gate`, `features`, non-weekly `Tests` lanes, `platform` (macOS + Windows), `x11`, `c`, `cpp`, `android` build (non-emulated), `libmoq C fixtures`, `BBB rendition alignment`, `Media (firefox player)`, `route-proof` (Agda), `kio-verify` (Verus), `kani`, `api-diff`, and the release dry runs (`Release FFI`, `Release Py FFI`, `Release JS`, `Release Swift Lib`, `Release Kotlin lib`, `libmoq`, `Release C`, `Release Cpp`, `moq-relay`, `moq-cli`, `moq-gst`, `Docker`, `moq.sh`, `rs uring`).
- **Move to `.github/workflows/weekly.yml` (signal-only):** paired Rust/JS/binding/browser benchmarks and `benchmark-site`, `quic-interop`, `ietf-conformance`, audits (`Audit`, `JS audit`, `Go audit`, `Python audit`), `tla`, `miri` / `miri-seeds`, `fuzz`, `Rust coverage` and `JS coverage`, `audio-quality`, `video-quality`, `Mesh replay (4/6 relays)`, weekly `Tests` lanes (`test route-bench`, `test steady`, `test drill-sensitivity`), `sizes` (Shipping sizes, calling or depending on its artifact builders cleanly or keeping its dry-run inputs), `oss-scanner`, `android` emulator, and `runner-vm`.

Implementation details:
- Keep `workflow_dispatch` on both workflows (preserving `bench-base` on the benchmark workflow).
- Update `sh/gh/previous-nightly.sh` so paired benchmarks look up the newest completed run of the new signal/weekly workflow that actually ran the paired bench group (falling back to historical `nightly.yml` runs on the first run after the split so the transition has a valid baseline).
- Update `.github/workflows/alert.yml` and `sh/gh/alert.sh` (`just gh check`) so both workflows are watched, and document the alignment note for [PR #10311](https://github.com/moq-dev/moq/pull/10311) (`release-checks.yml`) and [nightly-batch.md](/quest/0.22.0/ci/nightly-batch.md) (which will later fold them back under `quest`'s scoped batch step).
- Verify with `just gh check` (`actionlint`, `zizmor`, `alert.sh check-coverage`, and workflow unit tests).

Public API: none. Wire: none.

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - defines the release-check membership this split enforces
- [Nightly batches scoped to what changed](/quest/0.22.0/ci/nightly-batch.md) - long-term scoped batching and weekly tier
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - tracks every release-check Nightly member staying green
