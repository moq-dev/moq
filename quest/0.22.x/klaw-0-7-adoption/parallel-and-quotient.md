# [M] Benchmark parallel search and adopt Checker::quotient() + .audit()

## Goal

Speed up the heaviest `.live()`, `.properties()`, and `klaw::history()` workspace model suites with measured `.threads(n)` / `.parallel()` adoption (aligned with `.config/nextest.toml`) and shrink liveness/property state spaces by moving observer-only fields onto `Checker::quotient(...)` + `.audit()` / `.audit_limit(n)`.

Public API: none. Wire: none.

Non-goals: enabling `.threads(n)` / `.parallel()` on fast tests where threading overhead is a net loss, or introducing unverified quotient projections without `.audit()` / `.audit_limit(n)`.

## Plan

Reference the [klaw 0.7.0 changelog](https://github.com/kixel-ai/klaw/blob/v0.7.0/CHANGELOG.md) and [klaw 0.7.0 SKILL.md](https://github.com/kixel-ai/klaw/blob/v0.7.0/skills/klaw/SKILL.md).

1. **Benchmark `.threads(n)` / `.parallel()` on the heaviest model and history suites**:
   - Measure wall-clock runtimes of workspace `.live()`, `.properties()`, and `klaw::history()` tests after [cover-single-pass](/quest/0.22.x/klaw-0-7-adoption/cover-single-pass.md) and [properties-fairness-and-tasks](/quest/0.22.x/klaw-0-7-adoption/properties-fairness-and-tasks.md), including:
     - `rs/kixel-net/src/route/relay/tests/copies.rs`
     - `rs/kixel-net/src/route/tests/multicast_search.rs`
     - `rs/kuic/src/connection/streams/lease/model.rs`
     - `rs/moq-net/src/transport/open/model.rs`
     - `rs/moq-net/tests/integration/publisher_accounting.rs`
     - plus any other slow `klaw` suites surfaced by nextest timing.
   - Enable `.threads(n)` / `.parallel()` (placed before `.cover()` where `.cover()` is used) only where measurements show a real win, and add matching `[[profile.default.overrides]]` entries with `threads-required = N` in `.config/nextest.toml` (matching the existing `stale_model` override at `.config/nextest.toml:28-30`) so nextest does not oversubscribe cores.
2. **Audit `.live()` and `.properties()` models for `Checker::quotient(...)` + `.audit()` / `.audit_limit(n)`**:
   - Inspect workspace `.live()` and `.properties()` models for observer-only fields that inflate the state space without affecting transitions (for example, `gave: bool` in `rs/moq-net/src/transport/open/model.rs`, or witness/observer fields in other liveness models).
   - Move verified observer-only fields out of the quotient key with `Checker::quotient(...)` and guard every quotient with `.audit()` (or `.audit_limit(n)` for large/infinite concrete spaces) to verify bisimulation soundness.
3. **Measure and verify**:
   - Record before/after state counts and wall-clock runtimes for every converted suite.
   - Run `just check` and `just ci`.

## Required

- [Collapse duplicate .find() model searches into single-pass .cover()](/quest/0.22.x/klaw-0-7-adoption/cover-single-pass.md)
- [Adopt fair-free Checker::properties(), overlapping Fair::fairness, and klaw::tasks::Tasks](/quest/0.22.x/klaw-0-7-adoption/properties-fairness-and-tasks.md)

## Closes

- [#14242](https://github.com/moq-dev/moq/issues/14242)
