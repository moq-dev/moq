# [S] Cut CPU cost of five slow @moq/net and @moq/watch tests

## Goal

The five `@moq/net` and `@moq/watch` tests that still hit Bun's 5 s deadline under parallel `just ci` after [moq-dev/moq#13941](https://github.com/moq-dev/moq/pull/13941) run comfortably under the deadline by cutting redundant test work while keeping every behavioral assertion.

Non-goals: raising Bun's 5 s timeout; masking failures with retries; weakening invariants; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-25 from [moq-dev/moq#14011](https://github.com/moq-dev/moq/issues/14011). Open PR [moq-dev/moq#13983](https://github.com/moq-dev/moq/pull/13983) edits `js/watch/src/audio/decoder.test.ts`; coordinate cleanly if it lands first.

### Code context

- `js/net/src/track.test.ts:6576-6599` (`widening past the skip limit retries exact keys without replaying their neighbours`): runs `MAX_RUNS + 2` (`4,098`) batches (`MAX_RUNS = 4096` in `js/net/src/ledger.ts:35`), stamping 3 groups and draining on every iteration. `Ledger` already supports `options.maxRuns` (`js/net/src/ledger.ts:75`).
- `js/net/src/track.test.ts:7599-7670` (`the counted aggregates match a full fold of every subscriber`): runs `200` rounds x `60` steps (`12,000` steps) with full subscriber/aggregate comparisons on every step.
- `js/net/src/lite/drop_burst.test.ts:112-177` (`a window of more expired groups than the track records drains in a few recoveries`): runs `numRuns: 12` plus two large `examples` (`groups: 2200n` and `groups: 2809n` at lines `172-173`).
- `js/watch/src/audio/decoder.test.ts:2426-2474` (`keeps the learned spread after a minute at a fixed delay and one late burst` and `keeps the estimate across a pause, so one late burst after the resume does not raise the delay`): drive `livePlayback(1)` across 85 s (`run(85_000)`) and 28 s (`run(28_000)`) of 20 ms frames.

### Approach

1. **Profile first**: measure each of the five tests individually under Bun to confirm where CPU time is spent before trimming.
2. **Inject a small run cap for skip-limit testing**: expose an internal test-only `maxRuns` hook (reusing `Ledger`'s `options.maxRuns`) so `widening past the skip limit...` verifies skip-cap overflow cheaply with a small cap, while keeping one check of the real `MAX_RUNS = 4096` limit.
3. **Trim random rounds, oversized examples, and warm-ups without losing assertions**:
   - Reduce `the counted aggregates match a full fold of every subscriber` round/step counts while preserving full-fold coverage of joins, replacements, edits, fetches, and closes.
   - Right-size `drop_burst.test.ts` `examples` and `numRuns` so they still exceed the track's recorded-drop limit without draining thousands of redundant groups.
   - Shorten warm-up and fixed-delay/pause spans in `decoder.test.ts` while still proving the learned spread survives a fixed-delay stretch, a pause/resume, and one late burst.

Public API: none. Wire: none.

## Closes

- [#14011](https://github.com/moq-dev/moq/issues/14011)
