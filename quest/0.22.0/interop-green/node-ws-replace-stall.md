# [S] Fix intermittent Node WebSocket track replacement stall through a relay

## Goal

The lite-07 track replacement case in `test/interop/clients/js-native/replace.ts` consistently completes both track replacements and both past-edge fetches on Node over WebSocket even when the relay still holds multiple earlier groups, without relaxing assertions or timeouts.

Non-goals: loosening timeouts or `reach` assertions in `replace.ts`, retrying failed interop cells, or changing public API or wire formats.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12059](https://github.com/moq-dev/moq/issues/12059) (observed 2026-12-14 in `just test interop --all` during [moq-dev/moq#11837](https://github.com/moq-dev/moq/pull/11837), where only `track replacement js-native-node (websocket)` timed out without its completion marker while Node WebTransport and both Bun cells passed).

Observed trace: the relay logged an absolute fetch of group 69 and an open time start at 68, served groups 66 and 67 to the new reader, requested both groups from frame 1 upstream, finished sending 68 to both readers, and started one-shot recovery for `0..68`; no group 69 appeared before teardown.

Approach:

1. **Check `main` vs PR #11837**: first check whether the two-older-group (`66`, `67`) / `0..68` recovery ordering without group `69` reproduces on `main` or depends on [moq-dev/moq#11837](https://github.com/moq-dev/moq/pull/11837)'s time-placement change.
2. **Trace the observed ordering**:
   - Inspect `test/interop/clients/js-native/replace.ts:83-87` (`reach`), which currently reads at most one older group (`if (frame && frame.group < sequence) frame = await ordered.readFrame();`) assuming the relay delivers at most one older group before `sequence`.
   - Trace why both `66` and `67` were served, why `0..68` one-shot recovery started, whether either ordered reader stalled releasing its frame, and why group `69` never arrived before teardown (checking relay range/fill handling, JS ordered reader, and publisher fill responses).
3. **Deterministic regression and root-cause fix**: force the exact observed relay/reader/fill ordering in a deterministic test (without host-clock sleeps or host CPU load), fix the root cause in the relay, JS reader, and/or test as proven by the trace, verify the regression fails before the fix and passes after, and run `just test interop --tail --subscribers js-native-node` against a real relay.

Public API: none. Wire: none.

## Closes

- [#12059](https://github.com/moq-dev/moq/issues/12059)
