# [M] Leave headroom under @moq/publish's send estimate to drain uplink queues

## Goal

On a constrained uplink where WebTransport reports `estimatedSendRate`, `@moq/publish` keeps its offered wire rate (encoded video + audio + QUIC/MoQ/container framing) from overflowing the link and drains its local send buffer instead of holding a multi-second queue, while still letting Chromium's congestion controller discover recovered uplink capacity instead of pinning at a low bitrate.

In the `moq-dev/bench` `low-bw` scenario (700 kbps, 40 ms delay, 100 ms tail-drop queue, Chromium with `--enable-blink-features=WebTransportStats`), the sender-impaired `moq-js-relay` cells hold queue latency near the link's own ~100 ms instead of ~2 s while maintaining high frame delivery; unimpaired and receiver-impaired cells stay healthy; and a shaped uplink that drops (e.g., 4 Mbps to 700 kbps) and later recovers climbs back toward its ceiling instead of staying app-limited at the low rate.

Non-goals: public API breaks under `phase = "additive"`, wire protocol changes, browser padding probes (dropped in [probe](/quest/parked/probe/README.md)), shipping `WebTransport.getStats()` in stable Chrome (tracked by [browser-send-estimate](/quest/parked/probe/browser-send-estimate.md)), receiver-side sole-viewer feedback adaptation ([feedback-bitrate-adaptation](/quest/0.23/feedback-bitrate-adaptation.md)), or speculative changes to Rust's native QUIC publishers unless a separate measurement reproduces the same saturation there.

## Plan

Imported 2026-12-23 from [moq-dev/moq#13425](https://github.com/moq-dev/moq/issues/13425).

### Verified root cause on `main`

- In `moq-dev/bench#19` (`low-bw`: 700 kbps, 40 ms, 100 ms tail-drop netem queue, Chromium 156 with `--enable-blink-features=WebTransportStats`), the netem queue can hold at most 100 ms, so the observed 1.82-1.97 s video p50 latency (83-89% frames received) sits in Chromium's local WebTransport/QUIC send buffer, not in network bufferbloat.
- `Reload` (`js/net/src/connection/reload.ts:587-620`) polls `connection.stats()` every 100 ms via `tick` (`js/net/src/connection/ticker.ts:4`) and passes 100% of `stats.estimatedSendRate` straight into `this.#estimate.set(stats.estimatedSendRate)` (line `613`) feeding `this.allocator`.
- `Allocator` / `Plan` (`js/net/src/bandwidth.ts:54-90`) divides 100% of its input estimate across demanded tracks by priority (audio reserves 64 kbps Opus in `js/publish/src/audio/encoder.ts:519-535` and ignores its grant; video takes the remainder).
- `Video.Encoder` (`js/publish/src/video/encoder.ts:843-856`) targets `Math.min(bitrate, grant)` with zero overhead headroom, and in Chromium's `low-bw` run `estimatedSendRate` itself fluctuates between ~640 and ~840 kbps on a 700 kbps link. At seed 1's end, 720p targets 770,609 bps video + 64,000 bps Opus before QUIC/UDP/MoQ/container framing overhead, continuously exceeding 700 kbps so the local send buffer never drains.
- **App-limited constraint (`quest/parked/probe/README.md:21-29`)**: Chromium's QUICHE BBR2 filter stops raising `max_bw` when the sender is app-limited, and its CUBIC estimate stops growing when not cwnd-limited (and browser padding probes were dropped). Holding a permanent static discount under `estimatedSendRate` without recovering toward the full estimate would keep the sender app-limited after a capacity drop so `estimatedSendRate` never climbs back when the link opens up.

### Approach

1. **Shape the connection's media send budget in `Reload` (`js/net/src/connection/reload.ts`), keeping `Allocator` pure**:
   - Keep `new Allocator(estimate)` (`js/net/src/bandwidth.ts`) and `Stats` (`js/net/src/connection/stats.ts`) unchanged in public API and semantics (`Allocator` divides whatever media budget it is given cleanly, matching Rust's `moq_net::bandwidth::Allocator` and existing `js/net/src/bandwidth.test.ts` expectations; `connection.stats()` continues reporting raw transport `estimatedSendRate` and `rtt`).
   - Derive the connection's shared media budget inside `Reload` (in a dedicated internal helper fed from transport stats and egress state) before feeding `this.#estimate` into `this.allocator`, so every sender sharing the connection (fixed-rate audio, video, and multiple broadcasts) shares one capped media budget rather than applying headroom only to video's remainder.
   - Account for actual wire framing overhead (QUIC/UDP/IP + MoQ stream/frame headers + container framing) plus encoder overshoot in `js/publish/src/video/encoder.ts` (both `quantizer` mode in `js/publish/src/video/quantizer.ts` and `constant` mode) by measuring wire bytes vs encoded media bytes during `low-bw` runs rather than picking an ungrounded discount.
2. **Drive backoff from local queue/congestion signals and recover out of app-limited state**:
   - Wire local egress backpressure from the `js/net` send path (`js/net/src/lite/publisher.ts:3621-3785`, `js/net/src/stream.ts` write/close lag or unacknowledged in-flight group backlog against `stats.bytesSent` / `stats.bytesLost` / `stats.packetsLost`) together with RTT growth (`stats.rtt` from `getStats()`, tracking baseline minimum RTT for real network bufferbloat). This catches both an over-reported `estimatedSendRate` (e.g., 840 kbps on a 700 kbps tail-drop link, where wire RTT is bounded by 100 ms while Chromium's local send buffer grows) and real network bufferbloat.
   - When local send-queue lag or queueing RTT rises, apply an immediate asymmetric backoff below `estimatedSendRate` (covering audio + video + measured framing overhead) so Chromium's local queue drains toward the link's ~100 ms.
   - Once local send-queue lag and RTT return to baseline (queue drained) and a sender still wants more than its grant, recover the budget gradually back up to (and periodically briefly at) the full wire estimate so the sender exits app-limited state and Chromium's BBR2/CUBIC congestion controller can observe newly available capacity on a recovering uplink; if queue lag or RTT rises again on the recovery step, back off cleanly before a multi-second queue forms.
   - Verify whether `Video.Encoder` (`js/publish/src/video/encoder.ts:606-610` in constant mode and `quantizer.ts` in quantizer mode) lags grant drops enough to leave stale multi-second backlogs on `low-bw`, and tighten encoder response if measurements show it still contributes to queue buildup.
3. **Verification**:
   - Add deterministic unit tests with manual clocks in `js/net/src/connection/bandwidth.test.ts` (and unit tests for the send-budget controller) covering: multi-track audio+video budgets staying under wire capacity, immediate backoff under over-reported `estimatedSendRate` with local write/queue lag and under RTT inflation, recovery back toward the full estimate once congestion clears even while a flat `estimatedSendRate` has not risen yet (verifying the sender exits app-limited state), no starvation on healthy links, and null/absent `estimatedSendRate` holding the current rate.
   - Add or update unit tests in `js/publish/src/video/encoder.test.ts` for any encoder-side rate-following adjustments.
   - Reproduce and validate before/after in `moq-dev/bench` (with `--enable-blink-features=WebTransportStats` added temporarily to `args` in `adapters/moq-js-relay/driver.mjs`) using:
     `quest gate nix develop --command python3 -m runner .tmp/low-bw --adapter moq-js-relay --scenario low-bw`
     Record video p50 latency, player automatic delay, frames received, and encoder bitrates across sender-impaired, receiver-impaired, and unimpaired cells in PR `## Validation`.
   - Run a shaped Chromium uplink drop-and-recovery check (4 Mbps -> 700 kbps -> 4 Mbps with `--enable-blink-features=WebTransportStats`, e.g., via `moq-shaper` as in [browser-send-estimate](/quest/parked/probe/browser-send-estimate.md)) and record in PR `## Validation` that queue latency stays near ~100 ms during the 700 kbps phase and `estimatedSendRate` + encoded video bitrate climb back after the uplink recovers to 4 Mbps.
   - Run `just check` (including `just js test`).

Public API: none (`phase = "additive"`). Wire: none.

## Closes

- [#13425](https://github.com/moq-dev/moq/issues/13425)

## Related

- [Browser publishers adapt to their send estimate](/quest/parked/probe/browser-send-estimate.md) - tracks stable Chrome shipping `WebTransport.getStats()` (`estimatedSendRate`) by default
- [Probe up to a target bitrate](/quest/parked/probe/README.md) - documents Chromium's app-limited estimation behavior and the dropped browser padding probes
- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - receiver-side sole-viewer bitrate adaptation, orthogonal to uplink send-estimate headroom
- [Publishers learn their bitrate cap](/quest/parked/rate-grant.md) - AUTH grant `publish_rate` cap, orthogonal to congestion estimate headroom
