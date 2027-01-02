# [M] Fix delayed audio staying silent over a 100 ms link with 1 s audio groups

## Goal

Diagnose why switching into a delayed audio rendition with 1 s audio groups over a 100 ms link produces silent playout in `@moq/watch` (all 1,725 quanta silent across 4.6 s before switching back), fix the root cause without adding a new latency heuristic, and cover 200 ms–1,000 ms audio group spacings in `@moq/watch` alongside a parity check against `rs/moq-watch`.

Non-goals: masking the failure with larger buffers, timeouts, or a new latency heuristic; optimizing simulation or `js/hang` `Consumer` throughput (tracked separately in [js-hang-consumer-hot-paths-and-delayed-audio.md](/quest/0.22.0/test-flakes-16/js-hang-consumer-hot-paths-and-delayed-audio.md)); changing `@moq/watch` or `moq-watch` public APIs or wire formats.

## Plan

Imported 2027-01-02 from [#15247](https://github.com/moq-dev/moq/issues/15247) (discovered while profiling [#15244](https://github.com/moq-dev/moq/pull/15244), distinct from the simulation-cost flake in [#15204](https://github.com/moq-dev/moq/issues/15204)).

### Verified baseline on `main`

- `js/watch/src/delayed-audio.test.ts:124-127,300-316`: changing `audioGroup` (`:126`) from `200` ms to `1000` ms (`GOP`, keeping 20 ms packets arriving on schedule) in `"switching straight back resumes the primary, %p ms away"` (`:302`, `latency = 100`) selects `secondary` around 5,003 ms and `primary` around 9,603 ms, moves video onto the delayed clock, and outputs silence for all 1,725 audio quanta before switching back (vs 1,429 non-silent quanta at 200 ms groups).
- Relevant playout, lookahead, and sync surfaces to inspect:
  - `js/watch/src/media.ts:15-20` (delay join/caught/settled bounds).
  - `js/watch/src/audio/decoder.ts:547-580,960-1020,1554-1646` (subscription lookahead/max-delay, decode/reorder admission, and ring/buffer handoff).
  - `js/watch/src/sync.ts:482-536` (timeline reference, delay floor, and late-frame judgment).
- Rust counterpart to check for parity: `rs/moq-watch/src/player/test/delayed.rs` (note that `Room` at `:49` currently connects through an in-process `moq_tokio::origin::spawn()` with zero link latency, so parity testing must first introduce a 100 ms simulated link delay and verify the delay is active before concluding `rs/moq-watch` is unaffected).

### Steps

1. **Instrument and isolate the root cause:**
   - Trace the 1,000 ms audio-group `100 ms` link reproducer end to end across track subscription -> group arrival -> `Container.Consumer` -> `Audio.Decoder` -> `AudioBuffer` -> speaker quanta to pinpoint where secondary audio packets are dropped, skipped as late/stale, held back, or never admitted before switch-back.
   - Add a 100 ms simulated link delay to `rs/moq-watch/src/player/test/delayed.rs` (verifying observed arrival latency reflects the 100 ms link rather than zero-delay in-process `moq_tokio::origin::spawn()`) and test 1,000 ms audio groups to confirm whether `rs/moq-watch` shares the root cause; fix both `@moq/watch` and `rs/moq-watch` if so.
2. **Fix the root cause cleanly:**
   - Fix the underlying subscription, buffering, sync, or group-admission bug directly without adding a new latency heuristic, cap, or sleep.
   - Keep existing zero-delay, live-switch, audio-only, and off-declared-delay delayed-audio tests passing with no latency regression for 20 ms or 200 ms groups.
3. **Lock in regression coverage & evaluate `release` backport:**
   - Add a negative-control test in `js/watch/src/delayed-audio.test.ts` verified to fail before the fix and pass for 1,000 ms audio groups alongside 200 ms (plus intermediate spacings once [js-hang-consumer-hot-paths-and-delayed-audio.md](/quest/0.22.0/test-flakes-16/js-hang-consumer-hot-paths-and-delayed-audio.md) cuts per-quantum simulation cost; if that quest has not landed yet, keep the new 100 ms link case short and minimal, e.g. a single compact 1,000 ms case, so `delayed-audio.test.ts` stays well under Bun's 5 s timeout on busy CI hosts). Add matching 100 ms link coverage in `rs/moq-watch/src/player/test/delayed.rs`.
   - Once diagnosed, check whether the bug affects `origin/release` (`0.22.x`); if so, file a follow-up port quest in `quest/0.22.0/release/` (or note in PR `## Follow-ups` why `release` is unaffected).
   - Run `just js fast watch`, `just rs fast moq-watch`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15247](https://github.com/moq-dev/moq/issues/15247)

## Related

- [Eliminate O(G) per-packet hot paths in js/hang Consumer and delayed-audio test overhead](/quest/0.22.0/test-flakes-16/js-hang-consumer-hot-paths-and-delayed-audio.md) - separate performance/flake quest touching `delayed-audio.test.ts`
