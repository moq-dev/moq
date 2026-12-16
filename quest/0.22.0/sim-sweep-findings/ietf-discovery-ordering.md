# [S] Synchronize IETF discovery cancellation, renewal, and listing failure isolation

## Goal

Synchronize IETF request-stream cancellation, registration, and peer-listing failure isolation so both `auth::moqt_22_renewing_a_cancelled_announce_keeps_the_session` and `tracks_ietf::a_listing_of_our_own_peer_fails_alone` pass under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Failing cases under `KIO_SIM_PROBE=1`:
- `auth::moqt_22_renewing_a_cancelled_announce_keeps_the_session` (`rs/moq-net/tests/integration/auth.rs:152`, `random` seed `5043154923726111479`): renewal times out after cancelling the initial grant.
- `tracks_ietf::a_listing_of_our_own_peer_fails_alone` (`rs/moq-net/tests/integration/tracks_ietf.rs:108`, `random` seed 1): the unsupported error precedes sync on `moq-transport-20`.

Steps:
- Trace request-stream cancellation, registration, and per-listing synchronization in both cases to distinguish fixture ordering assumptions from production IETF synchronization bugs.
- Fix production synchronization where needed (inside `moq-net` internals, with no IETF-only public API), establish fixture preconditions from observed peer events, and keep independent listing failures scoped to their own streams.
- Verify both tests pass under `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Closes

- [#12049](https://github.com/moq-dev/moq/issues/12049)
