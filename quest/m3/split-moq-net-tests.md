# [L] Split moq-net unit tests out of rs/moq-net/src

## Goal

Move `moq-net`'s large inline `#[cfg(test)]` suites out of the library's source files so a test-only edit rebuilds none of `moq-net`'s 41 downstream crates and the test build gets faster, with identical test coverage and no public API or runtime behavior changes. A normal library build already strips `#[cfg(test)]` items before expansion, so the split saves the library build little beyond parsing; claim a library speedup only if `cargo build --timings` measures one (found re-reviewing [moq-dev/moq#9738](https://github.com/moq-dev/moq/pull/9738)).

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; dropping test coverage.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` after 24h multi-host CPU audit): ✅ split `moq-net`'s inline `#[cfg(test)]` suites out of `rs/moq-net/src/` into external test crate(s) in `m1` (rejected: leaving all unit tests inline in `rs/moq-net/src/`). Moved to `m3` on 2026-11-28, since it need not block `0.22.0`.

Baseline (2026-11-26):
- `rs/moq-net/src/` is 301,932 LOC total, of which 240,223 LOC (79.6%) is `#[cfg(test)]` vs 61,709 LOC of library code (`model/track.rs` = 40,038 LOC, `ietf/publisher.rs` = 22,959 LOC, `ietf/subscriber.rs` = 20,443 LOC).
- `moq_net` alone consumed 605 CPU-min (10.1 CPU-h) in 24h across `fedora`, `desktop`, and `nixos`, and its single-threaded frontend (~51s) sits on the critical path of every edit while cascading rebuilds to all 41 downstream crates in `rs/`.
- `rs/moq-net-tests` already exists for `fuzz`/JSON tests (`rs/moq-net-tests/Cargo.toml`), and `moq-net` already carries a `test-support` feature.

Approach:
1. Audit `rs/moq-net/src/` test modules by size (starting with `model/track.rs`, `ietf/publisher.rs`, `ietf/subscriber.rs`, `route/tests/`, and `session/`). The largest, `model/track.rs`'s ~25k-line `mod test`, is white-box (`use super::*`).
2. First move inline `mod test { ... }` bodies into their own files declared `#[cfg(test)] mod test;`, as `route/mod.rs` already does: the library build never reads them, so editing one rebuilds neither `moq-net` nor its dependents, and private access stays. Then move behavioral tests that only need public or `test-support` items into `rs/moq-net-tests` (splitting into multiple `[[test]]` binaries or sibling test crates only where parallel compile time wins without inflating link cost). Keep truly white-box unit tests that access private internals only when moving them would widen default public API; where narrow helpers are needed, gate them behind `#[cfg(feature = "test-support")]` with doc comments (since `sh/text.sh` forbids `#[doc(hidden)]`).
   A moved time-sensitive test loses the frozen wall clock: `model/clock.rs` freezes `wall()` only under `#[cfg(test)]`, which the library an external test crate links never gets, so a pool-stepping case such as `a_scale_less_track_ages_by_arrival_alone` would age with the host clock. Run such tests under `kio::clock::sim` or keep them in the unit-test harness.
3. Verify `sh/rs/select.sh` stops selecting `moq-net`'s 41 downstream crates when editing moved tests under `rs/moq-net-tests/`, and check which recipes such an edit runs, not just the package flags: `wants()` and `seeded()` match with `grep -w`, and `-` is a word boundary, so `moq-net` matches `moq-net-tests` and launches send-depth (with `moq-tokio`), no-async, and net-fuzz. Match whole package names.
4. Measure and report before/after: the normal `cargo build -p moq-net` library build alone, and the full test build for the same suites, each on (a) a test-only edit and (b) a 1-line edit to `rs/moq-net/src/lib.rs`. Check test-count parity per runner and feature set, not only in total: Miri runs only `moq-net`'s library tests under `path::tests::` and `model::frame::` in its strict pass, and `model::group::` in its Tree Borrows pass (`sh/rs/miri.sh`), the no-async run builds only `moq-net` (`sh/rs/net-features.sh`), and `moq-net-tests` enables `fuzz`, which forces `async`. Keep those tests in `moq-net` or move them to targets those runners build with the same features.

Steps 2 to 4 found re-reviewing [moq-dev/moq#9738](https://github.com/moq-dev/moq/pull/9738).
