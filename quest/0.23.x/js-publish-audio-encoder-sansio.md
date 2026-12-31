# [M] Extract sans-IO audio encoder state machine in js/publish

## Goal

Replace the ~700-LOC tangle of nested closures and mutable locals inside `js/publish/src/audio/encoder.ts` (`#encode`, lines 1054-1750, 2,289 LOC total) with an explicit, pure, sans-IO audio encoding state machine (events in -> typed `Encode | Flush | Reset | Write | Cut | Discontinuity | Abort` actions out), isolating WebCodecs `AudioEncoder` and track I/O in a thin shell, with deterministic unit and property tests covering every state transition.

Non-goals: changing `@moq/publish`'s public API (`just api-diff --deny`); replacing WebCodecs audio encoding with WASM (tracked in [kodecs-wasm-audio-fallback.md](/quest/0.23.x/kodecs-wasm-audio-fallback.md)); changing browser audio capture worklets (tracked in [browser-capture-audio-worklet.md](/quest/0.23.x/browser-capture-audio-worklet.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ extract an explicit sans-IO state machine from `js/publish/src/audio/encoder.ts` in `0.23.x` so turn/epoch/backlog/AAC-primer/Opus-retune/drain transitions are directly testable and cannot regress into stranded `owed`/`closing` drain promises (rejected: continuing to patch `#encode`'s ~15 mutually recursive closures over ~20 shared `let` variables).

### Steps

1. **Design pure sans-IO `AudioEncodeState` module (`js/publish/src/audio/machine.ts`):**
   - Model explicit state fields (`epoch`, `owed`, `closing`, `pending`, `outstanding`, `stale`, `fresh`, `contiguous`, `offset`, `paused`, `breakPending`, `recent`, `tail`, `aacPrimer`, `opusRetune`) and pure `step(event) -> Action[]` transitions.
   - Make every error/abort/close transition explicitly settle pending drain state so `owed`/`closing` promises can never strand.
2. **Refactor `js/publish/src/audio/encoder.ts` to a thin WebCodecs shell:**
   - Feed capture blocks, `AudioEncoder` output chunks, bitrate/config updates, discontinuity/pause signals, and errors into `AudioEncodeState`, executing only the returned actions (`encode`, `flush`, `reset`, `producer.encode`, `producer.cut`, `abort`).
3. **Add deterministic state-machine tests:**
   - Drive randomized/scripted event sequences (mid-flush errors, bitrate retunes, AAC priming, Opus DTX/retune, pause/resume, rapid close/reopen) against `AudioEncodeState`, asserting zero stranded drains, strict timestamp monotonicity, and clean resource settlement.
   - Keep all existing `js/publish/src/audio/encoder.test.ts` suites green.
4. **Verify:** Run `just js fast publish`, `just api-diff --deny`, and `just check`.

Public API: none. Wire: none.

## Related

- [Fix js/watch caption wedge & video queue cap, Resampler crash, Signal flush, and js/publish encoder bugs](/quest/0.22.0/browser-playout-publish-and-signals-bugs.md) - immediate `0.22.0` error-handling fixes in `encoder.ts`
- [Replace @moq/libav WebCodecs audio fallback with pure-Rust kodecs WASM](/quest/0.23.x/kodecs-wasm-audio-fallback.md) - clean encoder shell simplifies swapping backends
