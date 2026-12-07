# [S] Restore shared mbx build-cache hits for instruction benchmarks

## Goal

Verify whether replacing blanket `MBX_DISABLE=1` in `sh/rs/instructions.sh` with `CARGO_INCREMENTAL=0`, `MBX_LEARNED_INCREMENTAL=0`, and `MBX_EAGER_INCREMENTAL=0` restores shared `mbx` compile-cache hits while keeping exact instruction-count repeatability, and land the change only if both hold.

Non-goals: sacrificing instruction-count repeatability for cache hits.

## Plan

Tracked in [moq-dev/moq#10194](https://github.com/moq-dev/moq/issues/10194).

`sh/rs/instructions.sh` currently exports `MBX_DISABLE=1`, forcing cold builds on every `just rs instructions` run (violating the shared build-cache rule). `quest/m3/repeatable-instruction-counts.md` now covers only the follow-through after [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) (counts no longer follow load or path length, since swole `a99275d2`), leaving `MBX_DISABLE=1` in place.

Steps:
- Measure on the two prior reproducer cases (`sent_packets/bulk_sender` and 16-stream receive) before and after a comment-only edit with `CARGO_INCREMENTAL=0`, `MBX_LEARNED_INCREMENTAL=0`, `MBX_EAGER_INCREMENTAL=0` (and `MBX_DISABLE` unset).
- Confirm exact instruction-count repeatability AND real `mbx` cache hits from a second checkout; if exact repeatability fails, document the root cause and file an upstream `mbx` issue instead of shipping noisy counts.

Public API: none. Wire: none.

## Related

- [Repeatable instruction counts](/quest/m3/repeatable-instruction-counts.md) - dropping `--jobs 1` and the load/path caveats once counts are shown repeatable
- [moq's release checks take about 20 minutes](/quest/m3/ci/release-checks-fast.md) - `Instructions` is a release-check member

## Closes

- [#10194](https://github.com/moq-dev/moq/issues/10194)
