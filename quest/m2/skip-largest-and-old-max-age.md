# [S] Fix largest() after skip, JS refusal errors, and one-shot OLD Max Age

## Goal

Skipping the largest group settles `largest()` in both Rust (`moq-net`) and JS (`@moq/net`), JS fetch refusals preserve the caller's supplied error rather than normalizing to `NotFound`, and a one-shot fill's `SUBSCRIBE_OLD` verdict records `min(bound, old.max_age)` so a relay never settles a downstream reader on a wider `Max Age` than upstream judged.

Non-goals: JS buffered-frame clearing on `skip()` or `SKIP` on a taken one-shot fetch (tracked in [moq-dev/moq#10277](https://github.com/moq-dev/moq/issues/10277)).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10295](https://github.com/moq-dev/moq/issues/10295)): ✅ land in `m2` gating [cache-gap-soundness](/quest/m2/lite07-wire-invariants/cache-gap-soundness.md) (and transitively [lite07-finalize](/quest/m2/lite07-finalize.md)), since items 1-2 are regressions from [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) and item 3 violates the cache-soundness rule for lite-07 `SUBSCRIBE_OLD`.

Caused by:
- [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) - left `largest()` hanging after skipping the largest group in Rust and JS, and normalized JS fetch refusal errors to `NotFound` (found by retroactive Codex review in [moq-dev/moq#10288](https://github.com/moq-dev/moq/pull/10288)).
- Pre-existing (found re-reviewing [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138)): `SubFillRun` dropped `old.max_age` when rejecting with `Old`.

Fixes (each with a failing-first regression test, mirrored in Rust and JS where both have the path):
1. **Skipping the largest group settles `largest()` without setting `Largest Ended`**: in Rust (`rs/moq-net/src/model/group.rs:2834-2840`, `rs/moq-net/src/model/cache.rs:1215-1240`, `TrackState::skip_groups`) and JS (`js/net/src/track.ts:3559-3569`), let a permanent skip covering the largest group settle the local `largest()` stream while keeping `Largest Ended = 0` on the lite-07 wire (`drafts/draft-lcurley-moq-lite.md:871` reserves `Largest Ended = 1` for groups that finished or closed without being aborted). A retryable abort keeps `largest()` open. Add tests asserting both that `largest()` settles after a skip and that a subsequent `SUBSCRIBE_START` for another range sends `Largest Ended = 0` for the skipped group.
2. **JS fetch refusal error preservation**: in `js/net/src/track.ts:5158` (`refuse`), keep the caller-supplied error on the requesting fetch's refusal, normalizing only the range disposition, and restore `js/net/src/fill.test.ts:635-639`'s expectation to match Rust (`rs/moq-net/src/model/track.rs:10124-10144`) and `refuseGroups`'s doc.
3. **One-shot fill `OLD` `Max Age` preservation**: in `rs/moq-net/src/lite/subscriber.rs` (`SubFillRun`) and `rs/moq-net/src/model/track/fill.rs` (`Inner::reject`), preserve `old.max_age` and record `Hole::stale(min(bound, old.max_age))` so a relay whose local cache ceiling is wider than upstream's never settles a reader between the two on a verdict upstream never made.

Public API: none. Wire: none.

## Closes

- [#10295](https://github.com/moq-dev/moq/issues/10295)
