# [M] End warm-relay fetches of producer-skipped open groups with Skip

## Goal

When a track has `max_age = 0 s`, a live subscription opens a group stream, and
the producer subsequently skips that open group (after or alongside it becoming
`Old` on the live stream), a warm relay must end a subsequent `Fetch` of that
group with `Skip` rather than `NotFound` (`Rule::Ended`), matching cold relays
and direct publishers across both `rs/moq-net` and `js/net`. Pin the shrunk
reproducer script(s) from [#14659](https://github.com/moq-dev/moq/issues/14659)
under `vectors/cache-oracle/cases/` with no `KNOWN` exemption, and add focused
deterministic Rust and JS regressions.

Boundaries and non-goals:

- Do not weaken `Rule::Ended` in
  `rs/moq-net/tests/integration/cache_oracle/check.rs` or add a `KNOWN` entry.
- Do not violate the `moq-lite-07` `SUBSCRIBE_DROP` / `SUBSCRIBE_SKIP` rules in
  [the moq-lite-07 draft](https://github.com/moq-dev/moq/blob/6ce04716a703e889eed4f9142a25de6e37ca6b59/drafts/draft-lcurley-moq-lite.md#L928-L936):
  - "A publisher never skips a start it already dropped" on the same
    subscription.
  - "`SUBSCRIBE_DROP` speaks for its subscription alone ... a relay MUST NOT
    cache it as the Group's absence. A reader still owed a dropped Group asks on
    a new subscription, and independent relay fills and failover continue."
- Do not force `Fetch` to bypass valid cached `Skip` verdicts on `max_age`
  tracks.
- Do not violate lite-07 accounting invariants checked by
  `rs/moq-net/src/lite/publisher/accounting_model.rs` (every group start settles
  according to the draft rules without duplicate `Rule::Named` drops).
- Keep [#13236](https://github.com/moq-dev/moq/issues/13236) (empty-track
  bounded read `NotFound`, `check.rs:101-112`) and
  [#14660](https://github.com/moq-dev/moq/issues/14660) (`Fetch` racing
  `Finish`) separate unless proven identical.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

### Reproduce, trace, and pin

Pin the shrunk reproducer script(s) from
[#14659](https://github.com/moq-dev/moq/issues/14659)
(`a_cache_serves_nothing_past_its_max_age`, failing under both FIFO and random
schedules; compare with sibling
`vectors/cache-oracle/cases/skip_of_a_fetched_open_group.json`):

1. `MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250` (skipped group has key `2000`):

```json
{"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":0,"nanos":0},"capacity":null,"twin":false,"history":false,"steps":[{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Open","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"End":{"group":0,"end":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":8,"past":0},"priority":0}}}}]}
```

2. `MOQ_CACHE_SEED=6 MOQ_CACHE_CASES=250` (skipped group has key `0`, after a
   `Drain`):

```json
{"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":0,"nanos":0},"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Open","hole":"Skipped"}},"Drain",{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":null,"widen":false}}}}},{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"End":{"group":0,"end":"Skipped"}},{"Read":{"hop":0,"read":{"Fetch":{"at":{"group":0,"past":0},"priority":0}}}}]}
```

Also check `MOQ_CACHE_SEED=204 MOQ_CACHE_CASES=1000` (same shape with two more
groups) once fixed. Verify the pinned vector(s) fail on `main` in two fresh
processes with `Rule::Ended` (`NotFound` at the warm relay vs `Skip` at the
cold relay).

### Trace the exact source of `NotFound` and fix across Rust and JS

What is established on `main`:

- A live reader warms the relay on a `max_age = 0 s` track (`tune.max_age: null`).
- Group `0` (or `2000`) opens and starts streaming to the warm relay; a second
  group lands whole, superseding the open group under `max_age = 0 s`, and then
  the producer skips the open group (`End::Skipped`, calling
  `TrackState::skip_groups` at `rs/moq-net/src/model/track/state/drops.rs:236-308`).
- In the wire traces from `#14659`, the warm relay is told `SUBSCRIBE_SKIP` for
  the keys around the group but never for the group itself, whose stream it
  already had open.
- Per [the moq-lite-07 draft](https://github.com/moq-dev/moq/blob/6ce04716a703e889eed4f9142a25de6e37ca6b59/drafts/draft-lcurley-moq-lite.md#L928-L936), a publisher never sends
  `SUBSCRIBE_SKIP` for a start it already dropped on the same subscription, and
  a `SUBSCRIBE_DROP` (or non-skip group-stream reset) is subscription-scoped: a
  relay MUST NOT cache it as absence, and a later reader (such as the `Fetch`)
  must ask upstream on a new subscription/recovery where the producer's
  permanent `Hole::Skip` lives.
- Note that on lite-07 (`version.has_skip()`), `SubscribeResponse::Drop` in
  `rs/moq-net/src/lite/subscriber/serve.rs:1772-1775` calls
  `self.serving.drop_received(...)` -> `TrackState::account_dropped`
  (`rs/moq-net/src/model/track/state/drops.rs:928-941`), which writes only
  `eviction.lost` and `production.arrivals` (not `drops.map`).

Trace the full wire exchange and state transitions of both `seed=42` and
`seed=6` first to identify where `NotFound` actually originates:

1. **Live-subscription stream reset and drop accounting on the publisher**:
   Inspect `rs/moq-net/src/lite/publisher/serve_group.rs:978-1113`
   (`GroupServe::poll_serve`, `poll_closing`, `accounts`, `settle_reset`,
   `settle_failed`, `settle`), `rs/moq-net/src/lite/publisher/run.rs:1845-1915, 2015-2085`
   (`poll_forward_drop` converting `Hole::Old { max_age: None, .. }` to
   `Hole::Drop`, `mark_served`, `tell_span`), and
   `rs/moq-net/src/model/track/cursor.rs:1280-1398` (`Cursor::poll_drop`).
   Confirm whether the open group stream was reset with `Old` (or `Skip`) and
   what the publisher sent on the live subscription vs on the warm relay's
   subsequent fill/recovery request.
2. **Warm relay ingest, abort, and subsequent `Fetch` routing**:
   Inspect `rs/moq-net/src/lite/subscriber/ingest.rs:455-475` and
   `rs/moq-net/src/model/group/handle.rs:333-351` (`abort_received`),
   `rs/moq-net/src/lite/subscriber/serve.rs:1240-1268, 1772-1818` (`take_fill`,
   `SubscribeResponse::Drop`, `SubscribeResponse::Skip`),
   `rs/moq-net/src/lite/subscriber/fills.rs` (`RangeFills` refusal / `Recovery`
   handling of `Refusal::Scoped` / `Refusal::Skipped` / `NotFound`), and
   `rs/moq-net/src/model/track/consumer.rs:2163-2258` (`CachedFetch::poll_answer`).
   Pinpoint why the `Fetch` at the warm relay receives `NotFound` instead of
   observing upstream's `Skip` (e.g., whether the fill rides the existing live
   subscription that already accounted/dropped the key, whether `RangeFills`
   translates a recovery/scoped refusal into `NotFound`, or whether
   `CachedFetch` finishes with `NotFound` before upstream answers `Skip`).

Fix the verified root cause cleanly without violating the draft's no-skip-after-
drop rule or `accounting_model.rs`:

- Ensure a warm relay's subsequent `Fetch` of a group that was only dropped or
  reset non-permanently on the live subscription queries upstream (via a fresh
  subscription/recovery) and propagates upstream's permanent `SUBSCRIBE_SKIP`
  (`StreamError::Skip`) rather than failing with `NotFound`.
- Mirror the fix in JavaScript: inspect `js/net/src/lite/publisher.ts:238-246, 1980-1988, 2211-2300`,
  `js/net/src/lite/subscriber.ts`, `js/net/src/lite/fills.ts`, and
  `js/net/src/track.ts:4274-4287` (`#skipCopy`), sync JS in the same PR if the
  path is mirrored, and add a focused JS regression in
  `js/net/src/lite/publisher.test.ts` (or `subscriber`/`track` tests as matched
  by the root cause).

### Guard and verify

- Pin the shrunk vector(s) under `vectors/cache-oracle/cases/` (e.g.,
  `warm_relay_skipped_open_group_fetch.json`, plus the key-`0` `Drain` variant
  if distinct) with no `KNOWN` entry.
- Add focused deterministic Rust unit/integration tests covering both key `2000`
  and key `0` (after `Drain`) on `max_age = 0 s` tracks, plus `klaw`
  `accounting_model` verification.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    under both default FIFO and `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (twice
    in fresh processes).
  - `MOQ_CACHE_SEED=42 MOQ_CACHE_CASES=250`, `MOQ_CACHE_SEED=6 MOQ_CACHE_CASES=250`,
    and `MOQ_CACHE_SEED=204 MOQ_CACHE_CASES=1000` on
    `a_cache_serves_nothing_past_its_max_age`.
  - `just js fast net publisher`, `just js fast net cache-oracle.replay`,
    `just test interop --all`, `just check`, and
    `just api-diff --deny --changed=origin/main`.

## Closes

- [#14659](https://github.com/moq-dev/moq/issues/14659)

## Related

- [#13236](https://github.com/moq-dev/moq/issues/13236) - separate `NotFound` mismatch on empty tracks (`check.rs:101-112`)
- [#14660](https://github.com/moq-dev/moq/issues/14660) - separate warm-relay fetch `NotFound` racing track finish
