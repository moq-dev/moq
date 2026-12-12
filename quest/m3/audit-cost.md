# [L] Audit build and CI cost

## Goal

The merge gate, tests, builds, and shipped artifacts each earn their cost, with regressions since the last baseline fixed or added as follow-ups (dependencies belong to [audit-deps](/quest/m3/audit-deps.md), instruction size to [audit-instructions](/quest/m3/audit-instructions.md), and scheduled, release-gate, and dispatched jobs plus cache hit rates and cold builds to [audit-ci](/quest/m3/audit-ci.md)). Table every other workflow and job by unique signal, visibility, and runner minutes; find the merge gate's slowest, flakiest, or low-signal steps and needless path triggers; weigh per-test timing against bug-catching value; measure the heaviest crates and packages cold and incremental plus edit-to-signal latency; and attribute artifact size growth by package. Compare like with like and vet measurements with `quest context perf`. Delete what doesn't earn its cost (noting measured cost), move slow checks post-merge, fix flakes at root cause, or add follow-ups for structural wins; public API, feature, release-target, or build-vs-runtime trade-offs are maintainer decisions. Record baselines (commits, hosts, numbers) and rejected approaches in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Plan

Baseline: 2026-11-23 at `890ea4e531` (Nightly `45242597151` at `b29b90be29`: 219 jobs, **3,054.0 runner-minutes** total: `ubuntu-24.04-arm` 2,129.0m, `macos-latest` 291.5m, `ubuntu-24.04` 291.4m, `ubuntu-latest` 143.9m, Windows 135.5m, `self-hosted` 11.9m). The 12 `mutants` shards accounted for 847.7m (28% of Nightly); they were retired on 2026-11-28. Shipping sizes baseline at `b29b90be29`: `js/net` 158.7 KiB brotli, `js/hang` 180.4 KiB, `js/watch` 203.2 KiB, `js/watch-ui` 214.1 KiB, `js/publish` 208.3 KiB; `moq-relay` Linux x64 11.6 MiB, `moq-cli` Linux x64 20.7 MiB; `moq-ffi` `.text` 16.5 MiB (`moq_net` 4.2 MiB / 25.6%, `std` 3.6 MiB / 22.2%).

Previous runs: CI [moq-dev/moq#7603](https://github.com/moq-dev/moq/pull/7603), tests [moq-dev/moq#7600](https://github.com/moq-dev/moq/pull/7600), build time [moq-dev/moq#7602](https://github.com/moq-dev/moq/pull/7602) ([compile-time-audit.json](https://github.com/moq-dev/moq/blob/cb98f74a00/.github/compile-time-audit.json)), size [moq-dev/moq#6541](https://github.com/moq-dev/moq/pull/6541). Runner and cache infrastructure belongs to [CI cost and latency](/quest/m3/ci/README.md); dependencies belong to [audit-deps](/quest/m3/audit-deps.md).

### Check first

- CI: table `.github/workflows/` and latest Nightly jobs by signal, visibility (`alert.yml`, Pages, job summary), and runner-minutes (macOS is the scarce runner). Watch `moq-cli` macOS build time (35.8m). Each Pages report owns one `gh-pages` directory under `benchmark-pages` (`sh/gh/pages-publish.sh`). Shared default-feature FFI builds feed Go/Kotlin/Swift/C/C++. Still maintainer's call since m0: fold capture/play test builds into main test build or move to Nightly.
- Tests: inspect `cold/rust-test/*` and `cold/js-test/*` history; measure nextest slot time under `quest gate` pinned to the same CPUs. Kept on purpose: compressed-cache bound tests, io_uring timeout/backlog tests, macro UI compile failures, GStreamer reconnects, CLI export redundant-importer arms, and CLI report mid-import/late-sink/stdin-EOF tests.
- Build time: inspect `crate/*/instructions` cold and incremental rows. Fat LTO stays (reaffirmed 2026-11-02). Rejected, do not repeat: sharing moq-net BTree key types ([experiment](/.github/btree-build-audit.md)), moving MP4 readers from bare slices to cursors, generic transport session bodies ([moq-dev/moq#6176](https://github.com/moq-dev/moq/pull/6176)). Measure edits through `mbx` after warming incremental state, using `perf stat --no-scale` on hybrid hosts.
- Artifact size: `js/hang` grew from 597,180 raw bytes on 11-18 to 715,316 on 11-27 (+20%), and `js/net` +21%, mostly `@moq/net`'s `track`, lite subscriber and publisher, and `resume` (accepted in [Nightly](/quest/m3/ci/nightly/README.md) on 11-28); find what to trim before the 30-day 10% anchor starts around 12-18. On 12-03, 30 artifacts were already past 10% against 11-18, with the JS bundles up 21% to 29%, moq-relay up 16% to 18%, and libmoq up 13% to 15%. Part of the native growth is the intended native `rind` backend from [moq-dev/moq#10365](https://github.com/moq-dev/moq/pull/10365), which gives libmoq and the macOS relay a step of 5% to 7%. The 30-day comparison uses each series' full reported size, so that step still counts toward the 10% limit: trim the other growth below what remains, or accept the failures until 12-03's point becomes the anchor around 01-02. Compare complete Shipping sizes reports like-for-like; attribute native growth with `nm -S -C --defined-only` and JS bundles via `sh/size/bundles.ts`. Kept: whole Rust workspace in Python sdist minus `test_data` ([moq-dev/moq#6867](https://github.com/moq-dev/moq/pull/6867)). `opt-level = "s"` for bindings needs codec/crypto/FFI throughput measurements first.

## Role

- advice

## Scheduled

- 2026-11-30 - one week after the 2026-11-23 pre-0.22 audit run

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts
