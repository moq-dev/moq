# [M] Add reproducible head-to-head MoQ vs WebRTC vs LL-HLS benchmark and JS bundle comparison

## Goal

Ship an opt-in, reproducible head-to-head benchmark (`just bench-compare`) comparing MoQ (WebTransport/KBR and QMux WebSocket), WebRTC/WHEP (`moq export webrtc`), LL-HLS (`moq export hls --low-latency` + `hls.js`), and classic HLS from the **same live broadcast** over a shared drop-tail bufferbloat link covering both UDP and TCP, plus an apples-to-apples `esbuild` consumer bundle size comparison against pinned `hls.js` and `livekit-client`, and publish verified results in `doc/benchmarks.md` and `doc/concept/use-case/compare.md`.

Non-goals: gating the merge queue on wall-clock browser comparisons, using random packet loss (impair strictly with drop-tail bufferbloat per `AGENTS.md`), using UDP-only `rs/moq-shaper` for TCP arms (which cannot shape WebSocket or HLS traffic), or adding external media servers (`moq-cli` already provides `export webrtc` and `export hls --low-latency`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ build this head-to-head incumbent comparison suite in its own quest alongside [public-benchmark-scorecard](/quest/0.22.x/adoption/public-benchmark-scorecard.md) (rejected: surfacing existing MoQ-only suites without head-to-head incumbent numbers).

Steps:

1. **Head-to-head browser protocol comparison (`bench/browser/` + `just bench-compare`)**:
   - Feed one live synthetic bit-strip canvas broadcast (reusing `bench/browser/page/media.ts`'s frame-ID probe so all arms share identical source encoding and GOPs) through `moq-relay` + `moq-cli` into 5 browser player arms:
     1. `@moq/watch` over WebTransport (QUIC / KBR)
     2. `@moq/watch` over QMux WebSocket fallback
     3. Native `RTCPeerConnection` via `moq export webrtc` (WHEP)
     4. `hls.js` (`lowLatencyMode: true`) via `moq export hls --low-latency`
     5. `hls.js` classic mode via `moq export hls`
   - Sweep across clean loopback plus Linux network-namespace veth + `tc` (`netem` delay + `tbf` finite FIFO drop-tail queue, zero random loss) profiles covering UDP and TCP identically (4× BDP bufferbloat at 40 ms and 100 ms RTT, and a 4 -> 0.5 -> 4 Mbit/s capacity step) so WebTransport, WebRTC (no ICE bypass), QMux WebSocket, and HLS/LL-HLS traverse the exact same bottleneck. Verify every arm's bytes actually cross the shaped interface before reporting.
   - Report per arm: Time-to-First-Frame (p50/p95 ms), bit-strip glass-to-glass latency (p50/p95/p99 ms), freeze/rebuffer duration and spinner count, audio underruns, and capacity-step recovery time. Support `--smoke` (clean loopback, no `CAP_NET_ADMIN`) for fast correctness verification.
2. **Apples-to-apples JS bundle comparison**:
   - Add an on-demand script (isolated from root consumer deps, pinning `hls.js` and `livekit-client` under `bench/browser/` or `bench/compare/`) that runs the same `esbuild` minification + raw/gzip/Brotli measurement used by `sh/size/bundles.ts` across `@moq/{net,watch,watch-ui,publish,room}`, `hls.js`, and `livekit-client` (explicitly noting lazy-loaded `@moq/libav` and `cmaf` chunks).
3. **Document reproducible results**:
   - Record a fresh run (with host/browser/version disclosure and exact `just bench-compare` command) in `doc/benchmarks.md` and embed the summary comparison table in `doc/concept/use-case/compare.md` and `bench/README.md`.
   - Verify `--smoke`, unit tests, and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - network-namespace `tc` drop-tail shaping across both UDP and TCP arms

## Related

- [public-benchmark-scorecard](/quest/0.22.x/adoption/public-benchmark-scorecard.md) - owns `doc/benchmarks.md` and `git.moq.dev/bench/` Headline Scorecard
- [Performance audit](/quest/0.24/audit-perf.md) - recurring internal performance regression audit
