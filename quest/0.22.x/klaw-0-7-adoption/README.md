# Adopt new klaw 0.7 features across workspace models

## Goal

Adopt `klaw 0.7.0`'s fair-free `Checker::properties()`, overlapping `Fair::fairness`, `klaw::tasks::Tasks` helpers, `Checker::quotient()` + `.audit()`, and multi-threaded `.parallel()` / `.threads(n)` across workspace models.

Public API: none. Wire: none.

Non-goals: repeating the `stale_model.rs`, `copies.rs`, `relay_model.rs`, and `schedule.rs` cleanups the `klaw 0.7` migration made; adopting post-`0.7.0` `klaw` `main` tooling (`klaw-trace`, `klaw-cli`, `on_progress`, `Bound::Stopped`, `Histories::max_histories`); or changing public API or wire behavior.

## Plan

All children are patch-safe (`phase = "additive"` compatible, test-only):

- [Adopt fair-free Checker::properties(), overlapping Fair::fairness, and klaw::tasks::Tasks](/quest/0.22.x/klaw-0-7-adoption/properties-fairness-and-tasks.md) can start now.
- [Benchmark parallel search and adopt Checker::quotient() + .audit()](/quest/0.22.x/klaw-0-7-adoption/parallel-and-quotient.md) runs after it so runtime and state-count benchmarks reflect post-`.properties()` search costs, and closes [#14242](https://github.com/moq-dev/moq/issues/14242).

## Related

- [#14242](https://github.com/moq-dev/moq/issues/14242)
