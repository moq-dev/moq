# [S] Publish Headline Benchmark Scorecard on git.moq.dev/bench/ and doc/benchmarks.md

## Goal

Turn `moq-dev/moq`'s existing verified benchmarks (`bench/cc-sim`, `bench/browser/media`, `bench-relay`, `sh/size/bundles.ts`) into an adopter-facing proof surface: a Headline Scorecard at the top of `https://git.moq.dev/bench/` plus a dedicated `doc/benchmarks.md` page linked from `README.md`, `doc/concept/use-case/compare.md`, and `doc/setup/prod.md`.

Non-goals: building new head-to-head WebRTC/LL-HLS browser harnesses (tracked separately in [head-to-head-protocol-bench](/quest/0.22.x/adoption/head-to-head-protocol-bench.md)), or adding hard CI gates on noisy wall-clock numbers.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ ship the Headline Scorecard and `doc/benchmarks.md` from existing verified suites immediately, parallel to a separate quest for head-to-head incumbent comparison (rejected: skipping head-to-head comparison; dropping public benchmark docs).

Steps:

1. **Headline Scorecard on `git.moq.dev/bench/` (`sh/gh/bench-report.py`)**:
   - Extract a concise top-of-page **Headline Scorecard** block above the internal weekly regression tables in `regressions()` using **only series already recorded in weekly `history.json`** (`bench/weekly/README.md`): consumer JS first-load bundle bytes (`size/js/{net,hang,watch,watch-ui,publish}/{raw,gzip,brotli}`), shipping `moq-relay`/`moq` binary sizes (`size/...`), representative Rust relay/session swole throughput/fanout series, and video-quality VMAF rows (`video-quality/...`). Do not add new weekly CI jobs or pull unrecorded `bench-relay` / `bench-browser` runs into `regressions()`.
   - Emit `headline.json` alongside `index.html` in `index()` so docs and release notes can cite stable keys; add unit tests in `sh/gh/bench-report.test.py`.
2. **Add `doc/benchmarks.md` and wire into `doc/.vitepress/config.ts`**:
   - Present verified, dated tables with exact commit/host disclosure and copy-paste reproduction commands:
     - `bench/cc-sim/README.md` (KBR vs BBR3 vs CUBIC queueing delay under 1×–64× BDP drop-tail bufferbloat, 4 -> 1 Mbit/s capacity step, and simulcast step-down/recovery; explicitly disclose scenario parameters and note edge-case step-down work in [moq-dev/moq#13929](https://github.com/moq-dev/moq/issues/13929)).
     - Dated manual/release runs of relay scale & operator sizing (`bench/run.sh`, `bench-profile heap idle`, `relay_sim::slow_viewer_isolation`, `relay_reconnect_burst`, `.github/release-perf.md` / `bench/history/release-perf.md`).
     - Dated manual run of browser glass-to-glass latency & TTFF (`just bench-browser --scenarios media`, `bench/browser/page/media.ts`).
     - Live-tracked first-load browser JS bundle sizes and native binary sizes (`sh/size/bundles.ts`, linking `git.moq.dev/bench/`, noting lazy-loaded `@moq/libav` and `cmaf`).
   - Follow `quest context docs` rules: state conditions with every claim and describe only what ships.
3. **Link from `doc/concept/use-case/compare.md`, `doc/setup/prod.md`, and `README.md`**:
   - Replace unquantified latency/scale claims with links to `doc/benchmarks.md` and `https://git.moq.dev/bench/`.
   - Verify with `just ci` and `python3 sh/gh/bench-report.test.py`.

Public API: none. Wire: none.

## Related

- [head-to-head-protocol-bench](/quest/0.22.x/adoption/head-to-head-protocol-bench.md) - adds MoQ vs WebRTC/WHEP vs LL-HLS and `hls.js`/`livekit-client` bundle comparisons
- [readme-first-screen](/quest/0.22.x/adoption/readme-first-screen.md) - cites headline numbers in `README.md`
