# [S] Fold retag_with_publisher into Session::retag in 0.23

## Goal

Eliminate the permanent `_with_publisher` API shims introduced in [#14828](https://github.com/moq-dev/moq/pull/14828) (`Session::retag_with_publisher` and `Session::try_retag_with_publisher` at `rs/moq-net/src/stats.rs:2782-2820`) while `version.json` is in `phase = "breaking"` (`0.23`), folding publisher-identity updates cleanly into `Session::retag` and `Session::try_retag` across `moq-net`, `moq-relay`, tests, and migration guides.

Non-goals: changing `Grant.publisher` or `Usage.publishers` wire/JSON schema, or changing `Registry` refcounting or per-path publisher caps.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Remove `retag_with_publisher` and `try_retag_with_publisher` during `0.23`'s breaking phase and give `Session::retag` / `Session::try_retag` one clean long-term signature per `quest context` (*"prefer the clean long-term shape over permanent `_with_x` shims"*).

### Evidence

- `rs/moq-net/src/stats.rs:2782-2820` currently exposes four parallel methods:
  - `pub fn retag(&self, tier: Tier, label: impl Into<Path>)`
  - `pub fn retag_with_publisher(&self, tier: Tier, label: impl Into<Path>, publisher: impl Into<Option<String>>)`
  - `#[cfg(feature = "_relay")] pub fn try_retag(&self, tier: Tier, label: impl Into<Path>) -> bool`
  - `#[cfg(feature = "_relay")] pub fn try_retag_with_publisher(&self, tier: Tier, label: impl Into<Path>, publisher: Option<String>) -> bool`
- All four delegate to one private `retag_admitted` helper; duplicating them in a `breaking` milestone adds permanent API surface bloat.

### Steps

1. **Design and apply the unified `retag` / `try_retag` API (`rs/moq-net/src/stats.rs`):**
   - Replace `(retag, retag_with_publisher)` and `(try_retag, try_retag_with_publisher)` with a single `Session::retag` and `Session::try_retag` (either taking a small `SessionTag` / `Retag` struct or `(tier, label, publisher: impl Into<Option<String>>)`). Check all call sites across `rs/moq-net` and `rs/moq-relay` to pick the cleanest ergonomic shape that cannot accidentally forget to clear or update `publisher` on auth revalidation.
   - Delete `retag_with_publisher` and `try_retag_with_publisher`.
2. **Update callers, tests, and migration notes:**
   - Update all workspace callers (`rs/moq-relay`, `rs/moq-net/src/stats/tests.rs`, benches, docs, and `rs/moq-net/MIGRATE.md` in the unpublished `0.22 -> 0.23` section).
   - Mark the PR title `!` and document the breaking change in PR `## Impact`.
3. **Verify:**
   - Run `just rs test -p moq-net -p moq-relay -p moq-stats`, `just api-diff`, `just check`, and `just ci`.

Public API: breaking in `moq-net` (`0.23`, `phase = "breaking"`). Wire: none.

## Related

- [#14828](https://github.com/moq-dev/moq/pull/14828) - PR that introduced `retag_with_publisher` and `try_retag_with_publisher`
- [Fix stats::report benchmark after Registry cardinality cap and clean stale MIGRATE.md entries](/quest/0.22.0/fix-stats-bench-and-migrate.md) - sibling `moq-net::stats` follow-up
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - preserves `stats.rs` cleanly
