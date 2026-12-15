# [S] Wait for pending catalog includes to settle before answering the first master.m3u8

## Goal

`moq-hls` waits in `Broadcaster::poll_advertised` and `include::Producer::poll_advertised` (bounded by the existing `READY_TIMEOUT` in `master_of`) for every declared `catalog.include` entry to settle its catalog and enabled rendition bindings (with `Offline` includes settling promptly when listable variants already exist, while keeping the bounded `READY_TIMEOUT` wait when zero variants are listable) before answering the first `master.m3u8`, while keeping include media subscriptions lazy.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11975](https://github.com/moq-dev/moq/issues/11975)):
- ✅ Wait for all declared `catalog.include` entries to settle in `Broadcaster::poll_advertised` / `include::Producer::poll_advertised` bounded by `READY_TIMEOUT` (rejected: separate shorter include timeout in `master_of`; relying on player reloads).

Verified state on `main` (`841ee16fd6`):
- `rs/moq-hls/src/server/routes.rs:115-124` (`master_of`) waits on `kio::clock::timeout(READY_TIMEOUT, broadcaster.advertised()).await`, then renders `broadcaster.variants(query)`.
- `rs/moq-hls/src/export/mod.rs:450-462` (`Broadcaster::poll_advertised`) returns `Poll::Ready(())` as soon as `own.is_ready()` without checking whether `self.include` still has pending `catalog.include` entries or online includes whose catalogs/rendition bindings are still resolving.
- `rs/moq-hls/src/export/include.rs:144-172` (`include::Producer::poll_advertised`) returns `Poll::Ready(())` as soon as any single include entry has a listable rendition instead of waiting for all declared entries to settle, and treats `Current::Offline` / `Current::Failed` as `Poll::Pending`.
- `rs/moq-hls/src/export/renditions.rs:540-563` (`renditions::Producer::poll_advertised`) already waits for every enabled, non-refused rendition in a set (and returns ready for `lazy` renditions once the catalog is read, without subscribing to media).

Implementation guidance:
- **Wait for every declared include to settle (`rs/moq-hls/src/export/include.rs`)**:
  - Update `include::Producer::poll_advertised` so it evaluates every entry in `state.entries` (never short-circuiting on the first ready entry):
    - `Current::Pending` -> `Poll::Pending` (still awaiting the first `FollowIdentities` event; unannounced/refused includes transition immediately to `Current::Offline` or `Current::Failed` in `FollowIdentities::poll` at `include.rs:260-321`).
    - `Current::Failed(_)` -> settled (terminal refusal; does not block other siblings or own variants, and can settle even when zero variants are listable).
    - `Current::Offline` -> settled when the parent or another include already has listable variants (so an offline/unannounced include does not block a ready parent); when zero variants are listable across own and includes, stay `Poll::Pending` (bounded by `READY_TIMEOUT`) because an unrouted include transitions to `Current::Offline` while waiting for its next announcement (`include.rs:306-313`), and settling immediately would return an empty `404` instead of waiting for it to appear.
    - `Current::Online(identity)` -> wait until the include's catalog has been read (`identity.renditions.poll_catalogued(waiter)`, not `poll_advertised(waiter)`, so an open include catalog with zero enabled renditions settles without stalling until `READY_TIMEOUT`) and every enabled, non-refused rendition's broadcast binding has settled (`rendition.poll_resolved(waiter)` is ready or `rendition.poll_refused(waiter)` is ready), without ever subscribing to include media tracks (preserving catalog-only lazy demand).
  - Return `Poll::Ready(())` once every declared entry is settled (including when `state.entries` is empty), respecting the zero-listable-variants rule above so a parent with no listable own renditions keeps the bounded `READY_TIMEOUT` wait while an include is `Pending` or `Offline` instead of returning an immediate empty `404`.
- **Coordinate own and include readiness (`rs/moq-hls/src/export/mod.rs`)**:
  - Update `Broadcaster::poll_advertised` (and rewrite its doc comment at `rs/moq-hls/src/export/mod.rs:445-448` to match the new contract) so after the root catalog is read (`own` is ready, or `!self.renditions.listable()` with listable/settled includes), it waits for both own renditions and `self.include` (when present) to settle before returning `Poll::Ready(())`.
  - Keep `routes.rs::master_of`'s existing `READY_TIMEOUT` wrapper unchanged: if a slow or hung include never settles within `READY_TIMEOUT`, `master_of` still answers with whatever own and settled include variants are available, so a stuck include never blocks playable siblings past `READY_TIMEOUT`.
- **Verification**:
  - Add/update deterministic paused-clock tests in `rs/moq-hls/src/server/include_tests.rs` covering:
    1. Cold first `master.m3u8` when root own renditions are already ready and a declared include's catalog/bindings settle shortly after -> first `master.m3u8` waits and includes both root and include variants without starting include media demand.
    2. Multiple declared includes -> waits until all settle (not just the first).
    3. Unannounced/offline, minted-on-named-server, or denied (`403`) include -> settles immediately without waiting out `READY_TIMEOUT` when the parent has listable own variants (and `403` settles immediately even with no own variants), while an unrouted `Offline` include with zero listable parent variants still waits up to `READY_TIMEOUT` to appear rather than returning an immediate `404`.
    4. Open include catalog with zero enabled renditions -> settles immediately via `poll_catalogued` without stalling until `READY_TIMEOUT`.
    5. Stuck include (never answers catalog or binding) -> `master_of` times out at `READY_TIMEOUT` and still serves playable root/sibling variants.
    6. Existing tests (`an_include_does_not_hide_the_parents_first_variants`, `an_include_answers_the_master_when_no_own_rendition_is_listable`, `a_refused_include_is_listed_once_announced`, `a_named_server_lists_no_minted_include`) continue to pass.

Public API: none (behavior improvement to `Broadcaster::poll_advertised` and `Server` `master.m3u8` readiness). Wire: none.

## Closes

- [#11975](https://github.com/moq-dev/moq/issues/11975)
