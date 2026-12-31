# [S] Unify scale-less and history catalog-track reading across hang and moq-mux

## Goal

Extract one shared catalog-track reader for timed vs scale-less (`Info::timescale.is_none()`) catalog subscriptions so `rs/hang/src/catalog/consumer.rs`, `rs/moq-mux/src/catalog/msf/consumer.rs`, and `rs/moq-mux/src/catalog/history.rs` no longer maintain three parallel state machines for `Start::LATEST` downgrade, gap skipping, caught-up tracking, and abort-after-buffered-snapshot semantics, making the `#15043` / `#15057` divergence class unrepresentable.

Non-goals:
- Changing catalog JSON/MSF wire schemas or catalog snapshot semantics.
- Breaking any public `hang::catalog` or `moq_mux::catalog` API (`0.23.x` is `phase = "additive"`).
- Touching media track subscription (`quest/0.23/mux-consumer-subscribe.md` is separate).

## Plan

Decided 2026-12-30 (maintainer, 24h PR audit `/quest-plan`):
- ✅ Plan a `0.23.x` `[S]` quest to extract one shared catalog-track reader used by `hang`, `msf`, and `catalog::History` (rejected: putting it in `0.22.0` ahead of `0.23`; keeping the 3 independent implementations).

### Background

Following `#15011` (finished tracks in catalog), pre-lite-07 scale-less catalog tracks (`Info::timescale == None`) stalled unbounded exports on unproven gaps. `#15043` fixed `rs/hang/src/catalog/consumer.rs` (`resolve()` + `latest_subscription()`) and `rs/moq-mux/src/catalog/msf/consumer.rs`, but missed `rs/moq-mux/src/catalog/history.rs`. One hour later, `#15057` had to hand-roll a third independent `Start::LATEST` state machine (`struct Newest`, +180 lines) in `rs/moq-mux/src/catalog/history.rs`.

### Design

1. **Single shared track reader in `rs/hang/src/catalog/`** (since `rs/moq-mux` already depends on `rs/hang`, and `rs/hang` owns `catalog::PRIORITY` and `Edge`):
   - Factor out the raw group/frame-level catalog-track state machine (independent of Hang vs MSF JSON decoding) covering:
     - **Live / holding mode** (used by `hang::catalog::Consumer` and `moq_mux::catalog::msf::Consumer`): subscribes with `Start::LATEST`, `Start::Live { min: None, max: Some(delay) }` (delayed live start as in `hang::catalog::Consumer::new`), or `Range::ALL` (`holds`), detects `info().timescale.is_none()` on resolve and downgrades holding subscriptions to `Start::LATEST` / `holds = false`, drains to newest when not holding, advances `Edge` across `Item::Gap`, yields any already-buffered snapshot before surfacing a track error, and exposes `poll_caught_up`.
     - **Bounded history mode** (used by `moq_mux::catalog::History`): resolves `Info::timescale`; when timed, reads the requested span up to the initial `largest` including `Seek` step-back when the first snapshot in range cannot be read; when scale-less, reuses the exact same newest-only / gap-skipping / yield-before-abort / finished-track-error-tolerance mechanics and terminates after the single newest snapshot.
   - Keep the helper's public API minimal and strictly additive (prefer a clean, small documented additive type in `hang::catalog` with no `_`-prefixed Cargo feature, avoiding `retire-private-cross-crate-features` issues).
2. **Migrate all three callers & delete duplicated state machines**:
   - Port `rs/hang/src/catalog/consumer.rs`, `rs/moq-mux/src/catalog/msf/consumer.rs`, and `rs/moq-mux/src/catalog/history.rs` onto the shared reader, deleting the duplicated `Edge`, `resolve`, `latest_subscription`, and `Newest` loops.
3. **Behavioral regression coverage**:
   - Keep every existing regression test from `#15043` and `#15057` (`rs/hang/src/catalog/consumer/test.rs`, `rs/moq-mux/src/catalog/consumer/test.rs`, `rs/moq-mux/src/catalog/history/test.rs`, `rs/moq-mux/src/container/fmp4/history_test.rs`) green without loosening assertions.
   - Add a shared unit test matrix on the new reader covering timed vs scale-less, sparse unproven gaps, unreadable newest snapshot, buffered snapshot before track abort, and finished track with missing intermediate groups.

### Verification

- `just rs fast hang` and `just rs fast moq-mux`
- `just api-diff --deny` (strictly additive)
- `just ci`

Public API: additive (small shared catalog-track reader type in `hang::catalog`, or internal if scoped without breaking changes). Wire: none.

## Related

- [keep finished tracks in the catalog with their start and end](https://github.com/moq-dev/moq/pull/15011)
- [skip gaps on scale-less catalog history](https://github.com/moq-dev/moq/pull/15043)
- [read newest snapshot only in catalog::History on scale-less tracks](https://github.com/moq-dev/moq/pull/15057)
