# [M] Fix moq-transport-22 bounded subscription stalls under randomized task orders

## Goal

Bounded and narrowing/widening `moq-transport-22` subscriptions complete without stalling under any async task poll order, both directly and through a relay or simulated link.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; preserve cached-span whole-group delivery from [PR #13368](https://github.com/moq-dev/moq/pull/13368) and narrowing update floor preservation from [PR #13403](https://github.com/moq-dev/moq/pull/13403).

## Plan

Nightly's `rs sweep` lane (2026-12-24 run [51604982895](https://github.com/moq-dev/moq/actions/runs/51604982895/job/159502792136), a release-check suite member per [release checks](/quest/0.24/release-checks.md)) stalls in two `moq-transport-22` tests in `rs/moq-net/tests/integration/subscribe_ranges.rs`.

This quest covers both stalling tests together because both exercise `moq-transport-22` `REQUEST_UPDATE` / bounded range handling under randomized scheduling. If investigation shows their root causes diverge cleanly, the implementer may split the second fix into its own PR or follow-up issue (closing [#13668](https://github.com/moq-dev/moq/issues/13668) only once both tests are fixed). Note that closed issue [#12983](https://github.com/moq-dev/moq/issues/12983) is the deterministic half-bytes bug that [PR #13368](https://github.com/moq-dev/moq/pull/13368) already fixed (adding `a_bounded_span_over_cached_groups_arrives_whole`), not a duplicate of this stall.

### 1. Reproduce all failing seeds

Confirm all reported failures reproduce before changing code:

- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1 just rs test -p moq-net --features moq-net/async -E 'test(=subscribe_ranges::over_a_link::a_bounded_span_over_cached_groups_arrives_whole)'` (`rs/moq-net/tests/integration/subscribe_ranges.rs:964` via `over_a_link!` at `:1041-1048`): stalls with `moq-transport-22 round 4: stalled after []` (6 of seeds 1 to 8 fail; Nightly hit seed `16804543259680820471`).
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=13817965480499681751 just rs test -p moq-net --features moq-net/async -E 'test(=subscribe_ranges::a_bounded_span_over_cached_groups_arrives_whole)'`: stalls at round 7 without a link.
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=12605683184620470724 just rs test -p moq-net --features moq-net/async -E 'test(=subscribe_ranges::draft22_cold_widening_finishes_the_largest_group)'` (`rs/moq-net/tests/integration/subscribe_ranges.rs:688`): fails at `:728` with `relay=false: narrowing to 2 stalled`.

### 2. Trace and fix the root cause(s)

- Inspect the `moq-transport-22` subscription, fill, and `REQUEST_UPDATE` state machines in `rs/moq-net/src/ietf/subscriber.rs` (including the cached-span stitching and fill tracking changed in [PR #13368](https://github.com/moq-dev/moq/pull/13368)) and `rs/moq-net/src/ietf/publisher.rs` (including `update_range` and `fill_tail` changed in [PR #13403](https://github.com/moq-dev/moq/pull/13403)), plus demand/update propagation in `rs/moq-net/src/model/track/` and `rs/moq-net/src/model/resume/`.
- Determine why `a_bounded_span_over_cached_groups_arrives_whole` (with and without `over_a_link`) delivers zero groups and stalls on some rounds under randomized poll order, and why `draft22_cold_widening_finishes_the_largest_group` stalls waiting for the narrowed subscription (`future = 2`) to reach the publisher with `relay=false`.
- Fix the root cause(s) directly without masking stalls with retries, sleeps, timeouts, or looser assertions. If the fix touches shared model or protocol logic beyond Rust-only IETF state, check `js/net` for the same bug and keep both sides in sync.

### 3. Add deterministic regression tests and verify

- Add small deterministic regression test(s) (for example in `rs/moq-net/src/ietf/subscriber/stitch_tests.rs`, `rs/moq-net/src/ietf/publisher/serve_tests.rs`, or `rs/moq-net/tests/integration/subscribe_ranges.rs`) that trigger the exact root interleaving(s) without relying on random seeds and fail before the fix.
- Verify all listed seeds (`1` through `8`, `16804543259680820471`, `13817965480499681751`, `12605683184620470724`) and a fresh random-schedule sweep of `subscribe_ranges` pass.
- Run `just ci`, `just api-diff --deny`, and `just test interop --all` if wire or session handling changes.

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13668](https://github.com/moq-dev/moq/issues/13668)

## Related

- [PR #13368](https://github.com/moq-dev/moq/pull/13368) - added `a_bounded_span_over_cached_groups_arrives_whole` while fixing `#12983`
- [PR #13403](https://github.com/moq-dev/moq/pull/13403) - preserved `fill_tail` floor on narrowing `moq-transport` `REQUEST_UPDATE`s (`#13382`)
- [#12983](https://github.com/moq-dev/moq/issues/12983) - closed deterministic cached-span half-bytes bug fixed by [PR #13368](https://github.com/moq-dev/moq/pull/13368) (not a duplicate)
