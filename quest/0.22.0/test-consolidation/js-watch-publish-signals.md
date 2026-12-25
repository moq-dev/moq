# [L] Replace browser mock harnesses and spy piles in js/watch, js/publish, and js/signals

## Goal

Cut ~25k LoC (~60% of the 42.2k test LoC across staying Phase-2 JS packages `js/watch`, `js/publish`, and `js/signals`) by replacing ~1,500 LoC of duplicated hand-rolled `Fake*` WebCodecs/WebAudio `globalThis` mocks and 355 spy/call-count assertions with one tiny shared test adapter (~150 LoC), real Playwright browser quirk tests, and 3 state-machine property tests.

Non-goals: touching Phase-1 packages retiring under [rust2-wasm](/quest/0.23/rust2-wasm/README.md) (`js/{net,qmux,hang,json,msf,auth,stats}`), deleting `preview-transcode.ts` (owned by [delete-preview-transcode](/quest/0.23/delete-preview-transcode.md)), or changing public JS APIs.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ prune staying Phase-2 JS packages (`js/watch`, `js/publish`, `js/signals`) alongside Rust consolidation rather than deferring to `rust2-wasm` Phase 2.

Approach:

1. **Shared minimal WebCodecs/WebAudio adapter (~150 LoC)**:
   - Replace the duplicated per-file fake classes and `globalThis` monkey-patches in `js/publish/src/video/encoder.test.ts` (3,296L, 83 spies, 238L `FakeVideoEncoder`/`FakeVideoFrame`), `js/publish/src/audio/encoder.test.ts` (3,316L, 45 spies), `js/publish/src/audio/capture.test.ts` (899L, 6 `Fake*` classes), `js/publish/src/video/capture.test.ts` (934L, 18 `globalThis` patches), `js/watch/src/audio/decoder.test.ts` (2,889L, 63 spies, 518L `FakeContext`/`FakeWorklet`/`FakeData`), and `js/watch/src/video/decoder.test.ts` (3,149L, 23 spies, `Picture` fake, `as unknown as` stubs) with one tiny scoped adapter that restores globals cleanly (preventing leaks like [moq-dev/moq#13547](https://github.com/moq-dev/moq/issues/13547)).
   - Delete mock-call-count and probe-count tests (`probes`, `calls.suspend`/`resume`/`close`, `.configs`/`.options` snapshots) and redundant Bun simulations of Chromium/Firefox quirks already reproduced by Playwright Chromium/Firefox (`test/interop/clients/js/*.browser.ts`). **Keep** simulated Bun regression tests (using the shared minimal adapter) for Safari quirks (such as `encoder.test.ts:791` rejecting `bitrateMode: "quantizer"` with `TypeError` and `:1125` skipping HEVC that ignores Annex B) and any quirk Chromium/Firefox Playwright cannot reproduce or that needs PR-blocking feedback (`test/interop/README.md:469` notes Playwright WebKit is not Safari, and `*.browser.ts` runs daily signal-only mostly on Chromium).
2. **State-machine property replacements**:
   - Replace repetitive single-case tests in `js/watch/src/audio/ring-buffer.test.ts` (1,434L, 73 tests) and `js/watch/src/audio/buffer.test.ts` (976L) with **1 randomized ring write/read/truncate/seek/latency property test** that explicitly models and asserts stalls/underruns, overflow, declared-end tail drain, joins, and clock catch-up/correction **before** deleting any unit tests (note `test/audio-properties.ts` drains the ring every write with correction/comfort/latency disabled and does not cover those transitions).
   - Replace `js/watch/src/sync.test.ts` (1,097L, 49 tests) with **1 A/V sync clock monotonicity & skew property test**.
   - Replace `js/signals/src/index.test.ts` (2,119L, 106 tests, 2.03× prod LoC) with **1 randomized signal/computed/effect DAG property test** checking glitch-freedom, coalescing, equality semantics, and disposal cleanup.
3. **Validation**: run `just ci` and `just test harness`, reporting before/after test LoC, test count, Bun runtime, and `just js coverage` in `## Validation`.

Public API: none. Wire: none.
