# [M] Enforce publisher max age and fetch completion on warm relays

## Goal

A warm relay never serves finished groups past the publisher's `max_age` (unless a live feed or a known successor judges them fresh) and never hangs answering fetches on finished or lapsed tracks. All 6 cases from [#14200](https://github.com/moq-dev/moq/issues/14200) pass and are removed from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny --changed=origin/main` passes) with no public API or wire changes; preserve `AGENTS.md`'s cache rule (trust publisher `max_age` while held groups are fresh, and drop into a miss rather than inventing `OLD` or hanging once lapsed).

## Plan

### Verified code locations (`origin/main`)

- `rs/moq-net/src/model/track/producer.rs:2830-2850` (`TrackWeak::answers`) and `rs/moq-net/src/model/track/state/lifecycle.rs:942-967` (`TrackState::holds_read`): on a received copy (`own == false`), both `Read::Fetch(key)` (`producer.rs:2845`) and `Read::Subscribe` (`holds_read`) check only `slot.holds_whole()` without checking whether the held group has expired past `max_age`, causing a warm relay to claim it can answer a lapsed group or bounded subscription and then hang or serve stale media.
- `rs/moq-net/src/model/track/state/expiry.rs:14-27` (`TrackState::unfed_expired`): governs when a finished whole group with no live feed past it and no successor expires into a miss. Note that the finished-track fetch hang reproduces with a 1 s `max_age` as well as `0`, not only zero `max_age`.
- `js/net/src/track.ts:5307-5331` (`Producer.#answers` / `#holdsRead`) and `js/net/src/track.ts:2229-2244` (`#unfedExpired`): mirror `TrackWeak::answers` and `unfed_expired` in `@moq/net` with the same missing max-age check on released/closed copies. Update both Rust and JS together so `@moq/net` does not keep answering from lapsed copies.

### Cases to fix (6 cases in `vectors/cache-oracle/cases/`)

1. `copy_past_its_max_age`: a copy past its max age still answers, and the read never ends.
2. `lapsed_copy_served`: a group that lapsed is served again.
3. `lapsed_copy_read_from_a_time`: an open range from a time gets a lapsed group.
4. `supersession_across_refetch`: refetching a group forgets that a later one superseded it.
5. `verdict_behind_open_group`: a verdict already known waits behind an open group.
6. `fetch_past_max_age_of_a_finished_track`: a fetch of a finished track's group past `max_age` (reproduces with 1 s `max_age` too, not only `0`) never ends at a warm relay.

The earlier commits from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) referenced in [#14200](https://github.com/moq-dev/moq/issues/14200) are against an older `main`; re-derive clean fixes against current `main`.

### Verification

- Delete all 6 entries from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs` and confirm:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused unit tests in `rs/moq-net/src/model/track/test.rs` and `js/net/src/track.test.ts` covering `TrackWeak::answers` / `#answers`, `holds_read` / `#holdsRead` (bounded range on a released, finished copy past `max_age`), `unfed_expired` / `#unfedExpired`, finished-track fetches with both `0` and `1 s` `max_age`, refetch supersession, and verdicts behind an open group.
- Run `verify-resume`, `just check`, and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the cache oracle harness and `vectors/cache-oracle/cases/` fixtures

## Closes

- [#14200](https://github.com/moq-dev/moq/issues/14200)

## Related

- [Enforce Max Age on refetched time-keyed groups and cold copies](/quest/0.22.0/max-age-refetch-and-cold-copy.md) - shares `rs/moq-net/src/model/track/state/expiry.rs` and refetch expiry logic
- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - replays the shared oracle cases in `@moq/net`
