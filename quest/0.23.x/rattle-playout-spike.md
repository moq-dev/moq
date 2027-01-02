# [M] Build unified sans-IO playout, sync, and jitter core in Rattle

## Goal

Replace the repository's divergent hand-written playout, AV-sync, and jitter timing engines (`js/hang`, `js/watch`, `rs/moq-mux`, `rs/moq-audio`, and `rs/moq-watch`) starting with a single proven sans-IO Rattle state machine (`rattle/playout_clock`) compiled to both Rust (`mir2rs`) and JavaScript (`snek js` `mir2llvm` `wasm32`), landing `rattle/playout_clock` wired behind at least one shipped host (`js/watch/src/sync.ts` or `rs/moq-watch`, plus any other hosts that fit cleanly without breaking public APIs) directly in this PR.

Non-goals: changing published Rust or JS public APIs (`version.json` `phase = "additive"`); moving audio mixing or WebCodecs decode into Rattle here (native audio DSP/bus moves in [audio-bus-and-playout.md](/quest/0.24/rattle-media/audio-bus-and-playout.md) and [audio-dsp-processing.md](/quest/0.24/rattle-media/audio-dsp-processing.md)); changing wire or catalog formats.

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` rewrite spike audit) and updated 2026-12-29: originally scoped as a keep/drop evaluation spike that landed directly on keep.

Updated 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ convert from a keep/drop spike to a **mandatory native Rattle unification** (no automatic drop exit back to separate Rust/TS sync engines; land `rattle/playout_clock` + first host cutover once the measurable bar below passes, and complete full `moq-watch` / `moq-publish` migration in [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md)) (rejected: allowing a drop verdict keeping playout/sync in hand-written Rust and TypeScript).

### Problem baseline (verified on `main`)

Playout timing, arrival jitter estimation, AV presentation clock anchoring, hole-wait/stretch policy, and rendition cutover are currently maintained separately across five crates/packages:

- Browser container estimator (`js/hang/src/`): `container/jitter.ts` (456 LOC, driven through `container/consumer.ts`).
- Browser watch (`js/watch/src/`): `sync.ts` (1,360 LOC), `audio/buffer.ts` (746 LOC), `audio/decoder.ts` (1,602 LOC), `video/decoder.ts` (1,799 LOC), and `timeline.ts` (459 LOC).
- Native shared estimator, clock, and export jitter (`rs/moq-mux/src/`): `estimate.rs` (676 LOC), `sync.rs` (869 LOC), and `jitter.rs` (3,090 LOC + 2,181 test LOC).
- Native audio playout (`rs/moq-audio/src/`): `playout.rs` (1,317 LOC), `bus.rs` (3,281 LOC), `playback/driver.rs` (1,648 LOC), and `decode/consumer.rs` (1,680 LOC).
- Native player (`rs/moq-watch/src/`): `media.rs` (1,776 LOC), `player.rs` (727 LOC), `playback.rs` (645 LOC), and `select.rs` (459 LOC).
- Plus the 1,223-line normative IEEE-754 parity spec in `doc/concept/audio-jitter/SPEC.md`.

Recent regressions keep repeating across these copies (`#14866` audio outage max-delay overshoot, `#14862` native quality switch stepping video backward, `#14852` adjacent audio groups after stall, `#14621` delayed audio rendition switching across three codebases, and `#14384` reverted TS recording over `jitter.rs`).

### Implementation and measurement steps

1. **Isolated sans-IO Rattle core (`rattle/playout_clock`, ~600-800 LOC):**
   - Implement single-owner (`&mut self` + emitted action list) `#![never_panics]` `#![total]` state machines covering:
     - The `doc/concept/audio-jitter/SPEC.md` arrival jitter estimator.
     - Shared presentation clock + explicit `PlaybackMode` (`Live { delay, stretch, lookahead } | Dvr { start, speed } | Instant`) + bounded delay enforcement.
     - Audio ring backpressure / hole-wait / stretch decision policy and monotonic rendition-switch cutover (`Decode`, `Drop`, `PadSilence`, `Stretch`, `Resync`, `SwitchAt`, `EmitState`).
   - Prove in 64-bit Rattle MIR: `#![never_panics]`, `#![total]`, post-outage resume delay stays within configured `max` (preventing `#14866`), and rendition handoff never steps the presentation clock backward (preventing `#14862`).
   - Document the proven-vs-tested trust boundary explicitly (64-bit MIR proven; `mir2rs`, `snek js`, host bindings, and `klaw` liveness checks tested).
2. **Cross-language parity and host prototype:**
   - Run all policy conformance corpora under `doc/concept/audio-jitter/**/*.json` (top-level estimator traces, `estimator/switch-during-join.json`, `clock/corpus.json`, and `stretch/decisions.json`) against both `mir2rs` (Rust) and `snek js` (`mir2llvm` `wasm32`) outputs, comparing against the checked-in JSON vectors at the tolerances defined in `doc/concept/audio-jitter/SPEC.md` (`1e-6` ms for estimator targets; exact equality for stretch decisions and shifts; never importing the non-normative `reference.ts`). Comfort noise synthesis (`comfort/corpus.json`) and PCM splice DSP (`stretch/corpus.json`) stay in the host audio engines and are explicitly out of scope for the sans-IO policy core.
   - **If `cutover-js.md` took the pure-TS contingency** (so no `snek js` `wasm32` packaging pipeline exists in `rattle/` yet): do not build `wasm32` packaging from scratch inside this PR; either park the JS half behind `snek js` availability or land the Rust cutover and track the JS cutover in [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md).
   - Wire the generated core behind one host (`js/watch/src/sync.ts` or `rs/moq-watch`, never merging breaking API changes) to verify ergonomics, FFI/`wasm32` call overhead per frame, and how cleanly `PlaybackMode` collapses existing reactive signals/config knobs.
   - Evaluate whether `moq-mux/src/jitter.rs`'s export clock shares anything useful with this core or should remain a tiny separate recording/export pacer (aligning with [rattle-moq-jitter.md](/quest/0.23.x/rattle-moq-jitter.md)).
3. **Measurable bar, escalation exit, and land:**
   - **Measurable bar:** Per-frame `playout_clock` step overhead `<= 2x` the replaced Rust/TS implementation (and `< 1 us` per frame in Rust release builds), gzipped `@moq/watch` `wasm32` delta `<= 40 KiB` (matching `snek`'s web budget, when `snek js` is active), and zero conformance regression on `doc/concept/audio-jitter/**/*.json`.
   - **Fail-closed escalation exit:** Do not loop indefinitely or ship a regression past the bar. If bounded iteration misses the CPU or bundle-size bar, stop, record the measurements in the PR, file any needed `kixel-ai/snek` optimization issue, and park behind a `Maintainer:` `## Waiting` decision.
   - Report before/after LOC across `js/hang`, `js/watch`, `rs/moq-watch`, `rs/moq-audio`, and `rs/moq-mux`; gzipped `wasm32` delta for `@moq/watch` (when `snek js` is available); per-frame CPU overhead; and proof coverage/runtime.
   - Once the bar passes, land `rattle/playout_clock` and the verified non-breaking host cutover(s) directly in this PR (deleting the superseded internal sync/estimator logic on each cut-over host), leaving full `moq-watch`/`moq-publish` migration to [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md).

Public API: none (internal engine cutover). Wire: none.

## Related

- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - establishes the `mir2rs` + `snek js` `wasm32` pipeline and `rattle/` conventions this migration reuses
- [Verify and fix live delayed audio rendition switching across watch and HLS](https://github.com/moq-dev/moq/pull/14891) - stays independent; concrete cross-codebase parity pain point this migration unifies
- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.23.x/browser-shared-audio-mixer.md) - complementary browser audio I/O fast path below the playout policy core
- [Redesign HLS shared catalog history and decoupled TS recording export](/quest/0.23.x/hls-history-and-ts-recording.md) - separate recording pacer decoupling from `moq-mux/src/jitter.rs`

## Hosts

- linux - proving Rattle MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
