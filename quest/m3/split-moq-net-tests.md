# [L] Move moq-net's black-box unit tests into external test crates

## Goal

Shorten `moq-net`'s test build by moving the unit-test suites that need only public or `test-support` items out of the library's unit-test target (`moq_net "lib" (test)`, the build's critical path) into external test targets that compile in parallel, with identical test coverage and no public API or runtime behavior changes.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; dropping test coverage; widening the default public API to reach private internals.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` after 24h multi-host CPU audit): ✅ split `moq-net`'s inline `#[cfg(test)]` suites out of `rs/moq-net/src/` into external test crate(s) in `m1` (rejected: leaving all unit tests inline in `rs/moq-net/src/`). Moved to `m3` on 2026-11-28, since it need not block `0.22.0`.

Decided 2026-12-06 (maintainer, on [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872#issuecomment-7469001199)): ✅ land the in-crate file split first and keep this quest for the remaining external-crate move (rejected: finishing the move in that PR; dropping the remaining move).

Done in [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872): every inline test-only module under `rs/moq-net/src/` (153 modules, ~145k lines) now lives in its own file declared `#[cfg(test)] mod test;`, so a test-only edit rebuilds neither `moq-net` nor its dependents. After a test-only edit, a `moq-relay` build went from 33.4s (7 crates) to 0.5s (none), and the `moq-net` + `moq-net-tests` test build from 89.7s (3 units) to 37.2s (1 unit). That PR also fixed `sh/rs/select.sh` matching `moq-net` inside `moq-net-tests`.

What remains:
1. Find the suites that compile against the public API plus `test-support`. The five largest (`model/track/test.rs`, `model/resume/test.rs`, `model/origin/tests.rs`, `lite/subscriber/tests.rs`, `ietf/publisher/serve_tests.rs`, ~70k of the 145k lines) are white-box, so they stay: they reach private items through `use super::*`, and some also use `cfg(test)`-only harnesses (`crate::test_tracing`, `crate::lite::test_transport`) or crate-private modules (`coding`, `route::relay`). Where narrow helpers are needed, gate them behind `#[cfg(feature = "test-support")]` with doc comments (since `sh/text.sh` forbids `#[doc(hidden)]`).
2. Move those suites to `rs/moq-net/tests/` (default features) or `rs/moq-net-tests` (`fuzz` forces `async`), splitting into more `[[test]]` binaries only where parallel compile time wins without inflating link cost. A moved test's name changes, so update nextest filters that name it.
   A moved time-sensitive test loses the frozen wall clock: `model/clock.rs` freezes `wall()` only under `#[cfg(test)]`, which the library an external test crate links never gets, so a pool-stepping case such as `a_scale_less_track_ages_by_arrival_alone` would age with the host clock. Run such tests under `kio::clock::sim` or keep them in the unit-test harness.
3. Measure before/after with `cargo build --timings`: the `moq_net "lib" (test)` unit and the whole `cargo test -p moq-net -p moq-net-tests --no-run`, each on a test-only edit and a 1-line edit to `rs/moq-net/src/lib.rs`. Check test-count parity per runner and feature set, not only in total: Miri runs only `moq-net`'s library tests under `path::tests::` and `model::frame::` in its strict pass, and `model::group::` in its Tree Borrows pass (`sh/rs/miri.sh`), the no-async run builds only `moq-net` (`sh/rs/net-features.sh`), and `moq-net-tests` enables `fuzz`, which forces `async`. Keep those tests in `moq-net` or move them to targets those runners build with the same features.

## Related

- [#10890](https://github.com/moq-dev/moq/issues/10890) - the gate still selects every dependent on a test-only edit under `src/`
