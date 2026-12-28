# [S] Prevent starved @moq/watch audio from self-evicting adjacent groups

## Goal

A single transient audio stall on a clean or low-jitter live link in `@moq/watch` does not cause adjacent healthy 100 ms Opus groups to self-evict in a WebCodecs reset cascade, while preserving live latency, genuine missing-group skipping, and the 98% Clean audio coverage gate.

Non-goals: blindly flooring `readMax` to `join` in a way that regresses live latency or delays skipping genuinely missing groups, or changing public API or wire formats.

## Plan

Decided 2026-12-28 (triage, `/quest-import`): ✅ reproduce the stall-induced self-eviction deterministically with a manual clock, then fix the root cause in `@moq/hang` / `@moq/watch` (comparing at group boundaries in `#checkMaxDelay()`, mirroring `rs/moq-mux` per `AGENTS.md` Cross-Package Sync if container skip semantics change, and/or bounding starved `readMax` decay without hurting latency or missing-group skipping).

### Root cause

- `rs/moq-audio/src/encode/producer.rs:90` and `rs/moq-mux/src/container/join.rs:22`: default audio group join is `100 ms` (five 20 ms Opus frames spanning 80 ms intra-group).
- `js/watch/src/audio/decoder.ts:468, 499-506` and `js/watch/src/audio/buffer.ts:6-16`: a single transient stall flips `#starved = true`, dropping `allowance` to `Duration.ZERO` and collapsing `readMax = holeWait(held, 0) = held + 30 ms` (~50-70 ms on a clean link, shorter than a single 100 ms Opus group's 80 ms intra-group span).
- `js/hang/src/container/consumer.ts:1139-1142`: `#checkMaxDelay()` checks `max - successor >= threshold`, where `max` advances across intra-group frames of the successor group itself. Once `readMax` falls below one group's intra-group span, the successor's own trailing frames exceed `threshold` past `successor`, evicting `first` and triggering WebCodecs `flush()`/`reset()` (`js/watch/src/audio/decoder.ts:1049-1097`) in a self-sustaining cascade.

### Changes

1. **Deterministic reproduction first**:
   - Reproduce the exact cascade in `@moq/watch` / `@moq/hang` tests on a manual clock, recording group-boundary timestamps, `readMax`, `first`/`successor` eviction decisions, `#starved` transitions, and WebCodecs reset counts on a 100 ms Opus stream with a single transient stall.
2. **Fix at root cause (with Rust/JS parity)**:
   - Inspect whether `#checkMaxDelay()` (`js/hang/src/container/consumer.ts:1139-1142`) should compare against the newest group boundary (or only evict once a later group's start exceeds `successor + threshold`) rather than letting intra-group frames of `successor` evict `first`, and check whether `rs/moq-mux/src/container/consumer.rs:1258-1262` shares the same intra-group self-eviction bug, keeping `js/hang` and `rs/moq-mux` aligned per `AGENTS.md` Cross-Package Sync.
   - Check `#runStalls` / `#runSubscribeMaxDelay` (`js/watch/src/audio/decoder.ts:456-515`) to ensure `#starved` recovery and `readMax` decay cannot trap healthy adjacent groups without delaying genuine gap skips or inflating clean-link latency.
   - Note minor rebase overlap with open PRs [#14814](https://github.com/moq-dev/moq/pull/14814) and [#14726](https://github.com/moq-dev/moq/pull/14726), which also touch `js/watch/src/audio/decoder.ts`.
3. **Verification**:
   - Keep the deterministic manual-clock regression tests in `@moq/hang` and `@moq/watch` (and `rs/moq-mux` if mirrored) verifying: (a) a single transient stall on 100 ms Opus groups does not cascade-evict adjacent healthy groups, and (b) a genuinely missing/stalled group still skips on budget without added latency.
   - Verify the 98% Clean audio coverage gate still passes, and run `just check`.

Public API: none. Wire: none.

## Closes

- [#14810](https://github.com/moq-dev/moq/issues/14810)
