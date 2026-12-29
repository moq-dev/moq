# JSON codec properties

The Rust `moq-json` and JS `@moq/json` unit suites each run 256 Snapshot and 256 Window codec
sequences with the fixed seed `7171953`. They use maintained shrinking
libraries, proptest and fast-check. Both generate bounded JSON trees and
persistent-object edits, including nested nulls, empty objects, added and
removed keys, type changes, arrays, non-object roots, and prototype-named keys.
They route every emitted frame through the Decoder, commit it, and compare the
reconstructed JSON after every update, including updates that emit nothing.
Snapshot sequences vary whether deltas are enabled and when the encoder resets or restates a value.

Window traces contain pushes, clamped pops, resets, and restatements. They vary
whether ops are enabled and optionally bound checkpoint size. A separate unbounded logical window
checks the exact push, pop, and skip events for readers following every group,
joining late, or dropping whole groups. The model never reads the encoder's
checkpoint suffix. It also checks that following readers retain the complete
window, pushes are unique, and skips never cover received records. Shared
`rs/moq-json/tests/window-vectors.json` fixtures pin both bytes and decoded events,
or a refusal where `events` is absent.

`just test json-properties` runs `just test audio-properties`, runs all four JSON
properties with 4096 cases and a fresh seed (plus `@moq/signals` property tests),
prints that seed, then sweeps JS codec cost over document size and changed
keys. Nightly runs this recipe. Replay a failure
with its printed settings:

```sh
MOQ_JSON_SEED=7171953 MOQ_JSON_CASES=4096 just test json-properties
```

Either setting can also be passed to the ordinary per-language unit suite.
Seed values are integers from 0 through 2147483647; case counts are positive
integers in the same range. The libraries print the shrunk input, including its
configuration, and fast-check also prints a replay path. Matching seeds do not
mean matching generated sequences across the languages.

To keep a minimized failure, paste the JSON line printed by either runner into
the matching array and give the case a descriptive name.

- [Snapshot histories](../vectors/json/snapshot-regressions.json) include the delta setting, values, resets, and restatements.
- [Window histories](../vectors/json/window-regressions.json) include the configuration, edits, resets, group drops, and join point.

Both suites replay every saved history regardless of seed. Keep the failing
seed and property intact. Use [snapshot vectors](../rs/moq-json/tests/vectors.json)
for single value pairs and [window vectors](../rs/moq-json/tests/window-vectors.json)
for individual frames.
