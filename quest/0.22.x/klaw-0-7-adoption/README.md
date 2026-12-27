# Adopt new klaw 0.7 features across workspace models

## Goal

Adopt `klaw 0.7.0`'s single-pass `.cover()`, fair-free `Checker::properties()`, overlapping `Fair::fairness`, `klaw::tasks::Tasks` helpers, `Checker::quotient()` + `.audit()`, and multi-threaded `.parallel()` / `.threads(n)` across workspace models.

Public API: none. Wire: none.

Non-goals: repeating the `stale_model.rs`, `copies.rs`, `relay_model.rs`, and `schedule.rs` cleanups the `klaw 0.7` migration made; adopting post-`0.7.0` `klaw` `main` tooling (`klaw-trace`, `klaw-cli`, `on_progress`, `Bound::Stopped`, `Histories::max_histories`); or changing public API or wire behavior.

## Plan

All children are patch-safe (`phase = "additive"` compatible, test-only):

- [Collapse duplicate .find() model searches into single-pass .cover()](/quest/0.22.x/klaw-0-7-adoption/cover-single-pass.md) and [Adopt fair-free Checker::properties(), overlapping Fair::fairness, and klaw::tasks::Tasks](/quest/0.22.x/klaw-0-7-adoption/properties-fairness-and-tasks.md) are independent and can land in parallel.
- [Benchmark parallel search and adopt Checker::quotient() + .audit()](/quest/0.22.x/klaw-0-7-adoption/parallel-and-quotient.md) runs after both siblings so runtime and state-count benchmarks reflect post-`.cover()` and post-`.properties()` search costs, and closes [#14242](https://github.com/moq-dev/moq/issues/14242).

## Related

- [#14242](https://github.com/moq-dev/moq/issues/14242)
