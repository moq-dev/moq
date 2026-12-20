# [S] Fix browser Opus publisher dropping a 20 ms frame under full-matrix interop load

## Goal

Identify and fix why the browser Opus publisher drops a 20 ms frame under full-matrix interop load (starting with silent admission cuts in `js/publish/src/audio/encoder.ts`), keeping tone continuity checks intact and adding a deterministic regression test. Non-goals: loosening tone continuity assertions, adding retries, or changing public APIs or wire formats.

## Plan

Imported 2026-12-20 from [moq-dev/moq#12629](https://github.com/moq-dev/moq/issues/12629) (auto-settled internal Interop flake per [quest/README.md](/quest/README.md)).

Observed during [moq-dev/moq#12588](https://github.com/moq-dev/moq/pull/12588) on Linux `just test interop --all` (at `1a3b63f347`): both `js -> js-native-node` and `js -> js-native-bun` on `moq-lite-07` failed with byte-identical decoded PCM and timestamp files showing a 20 ms gap (`1,451,000 µs` followed by `1,491,000 µs`, 960 samples/ch at 48 kHz, phase discontinuity of roughly -0.2 cycles at 440 Hz and +0.2 cycles at 660 Hz). Both cells passed in isolation (`just test interop --publishers js --subscribers js-native-node,js-native-bun --serial`).

- Trace the browser file source, audio encoder admission, and relay input for the dropped frame under full-matrix CPU contention, starting with `submit` in `js/publish/src/audio/encoder.ts:1100-1105`, where `outstanding >= limit` silently calls `cut()` and drops the frame with no log line.
- Fix the root cause so normal interop load does not silently drop a 20 ms Opus frame, and log admission cuts cleanly when true overload occurs instead of dropping frames silently.
- Keep the tone continuity checks intact, add a deterministic regression test covering the failure mode, and verify the affected interop cells pass.

Public API: none. Wire: none.

## Hosts

- linux - observed on Linux full-matrix interop runs

## Closes

- [#12629](https://github.com/moq-dev/moq/issues/12629)
