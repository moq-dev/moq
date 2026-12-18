# [S] Fix intermittent Node WebSocket track replacement stall through a relay

## Goal

The lite-07 track replacement case in `test/interop/clients/js-native/replace.ts` consistently completes both track replacements and both past-edge fetches on Node over WebSocket even when the relay still holds multiple earlier groups, without relaxing assertions or timeouts.

Non-goals: loosening timeouts or `reach` assertions in `replace.ts`, retrying failed interop cells, or changing public API or wire formats.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12059](https://github.com/moq-dev/moq/issues/12059) (observed once on 2026-12-14 in `just test interop --all` during [moq-dev/moq#11837](https://github.com/moq-dev/moq/pull/11837), where only `track replacement js-native-node (websocket)` timed out without its completion marker while Node WebTransport and both Bun cells passed).

Observed trace: the relay logged an absolute fetch of group 69 and an open time start at 68, served groups 66 and 67 to the new reader, requested both groups from frame 1 upstream, finished sending 68 to both readers, and started one-shot recovery for `0..68`; no group 69 appeared before teardown.

Not reproduced on `main` (which includes #11837) as of 2026-12-16: the `--tail --subscribers js-native-node` lane, 60 sequential one-core-pinned runs against a local relay, JS runs that subscribe before writing the replacement's group (0/5/50 ms), and a one-off Rust sim run of the whole round through a relay under a link-latency sweep (not kept: it neither reproduced the ordering nor matched the JS concurrent frame reads) all passed, with no reader receiving more than one older group.

`replace.ts` now logs each round, every fill its handler sees, each group the continuing and new readers return, the past-edge write, and the fetch's resolution and payload. A handler or early fetch failure fails the round at once, and any failure prints `replace: failed:` before teardown. On recurrence, read the cell's log with the relay log:

1. A `replace: failed:` line names the broken assertion: two older groups before the replacement (`reach`) points at the relay's time placement; a fill past the replacement points at what the publisher was asked.
2. Without one, the last `replace:` line shows which reader stalled and whether group 69 was written: trace that reader's wait through the relay's recovery and the JS ordered reader.

Then force that ordering in a deterministic test in the responsible layer (without host-clock sleeps or host CPU load), fix the root cause, verify the test fails before the fix, and run `just test interop --tail --subscribers js-native-node`.

## Waiting

- moq-dev/moq: another failure of `track replacement js-native-node (websocket)` in an interop run, with the `replace:` progress lines; check recent interop runs' `replace-js-native-node-websocket.log` and relay log (scheduled-run artifacts are kept seven days).

## Closes

- [#12059](https://github.com/moq-dev/moq/issues/12059)
