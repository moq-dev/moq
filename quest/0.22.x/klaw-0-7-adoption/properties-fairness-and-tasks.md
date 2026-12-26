# [M] Adopt fair-free Checker::properties(), overlapping Fair::fairness, and klaw::tasks::Tasks

## Goal

Adopt `klaw 0.7.0`'s fair-free `Checker::properties(&[...])`, overlapping / outcome-dependent `Fair::fairness(&self, event, next, out)`, and `klaw::tasks::Tasks` async polling helpers across workspace models where they remove ghost state, boilerplate `Fair` impls, split fairness events, or custom `Wake`/`AtomicWaker` harnesses.

Public API: none. Wire: none.

Non-goals: collapsing duplicate `.find()` passes (owned by [cover-single-pass](/quest/0.22.x/klaw-0-7-adoption/cover-single-pass.md)), benchmarking `.threads(n)`/`.parallel()`, or adding `Checker::quotient()` (owned by [parallel-and-quotient](/quest/0.22.x/klaw-0-7-adoption/parallel-and-quotient.md)).

## Plan

1. **Adopt fair-free `Checker::properties(&[...])` and overlapping `Fair::fairness`**:
   - Audit workspace `Machine` and `Fair` models for places where `Checker::properties(&[...])` (`Property::recoverable`, `can_reach`, `*_within`, `once`, `historically`, `since`, `eventually_within`, and `leads_to_within`, usable both standalone without `Fair` and inside `.live()`) lets models drop ghost booleans/step counters or directly check recovery and step bounds without a boilerplate `Fair` impl.
   - Audit the workspace `Fair` impls for places where `Fair::fairness(&self, event, next, out)`'s multiple overlapping and outcome-dependent fairness promises simplify fairness classes or remove split events.
   - Convert only models where the new APIs measurably simplify state or strengthen checked properties; note audited models intentionally left unchanged.
2. **Audit async future/driver history models for `klaw::tasks::Tasks`**:
   - Audit `rs/moq-net/src/session/tests/idle_model.rs` (currently maintaining a custom `Wake` + `futures::task::AtomicWaker` polling harness across `Wake`, `spawn_around`, `Subject::poll`, and `Subject::settle`) and other async `klaw` models with custom `Wake` harnesses (such as `rs/moq-hls/src/export/driver/model.rs` and `rs/moq-relay/src/auth/refresh/model.rs`).
   - Adopt `klaw::tasks::Tasks` helpers (`TaskStep`, `Tasks::offer`, `offer_with_cancels`, `apply`, `replay`, `check_stuck`, `check_settled`, `spawn_background`, `poll_spurious`, and per-poll fresh `Waker` `orphaned()` stale-waker detection) where they simplify the harness or strengthen wakeup coverage without weakening `kio::clock::sim` determinism.
3. **Verify**:
   - Run all affected model test suites and run `just check` and `just ci`.

## Related

- [#14242](https://github.com/moq-dev/moq/issues/14242)
