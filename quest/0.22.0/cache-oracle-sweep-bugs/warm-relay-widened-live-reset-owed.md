# [M] Stop warm-relay live-join Old resets from dropping widened group 0

## Goal

A live reader that joins a warm relay with a 1 s `max_age` while the relay
holds open group `0` (from an earlier fetch) and then lifts its `max_age` with
`SUBSCRIBE_UPDATE` (`max_age: null`, `widen: true`) must receive group `0`
whole once group `0` drains, matching direct and cold relays (`Rule::Owed`).
Pin the shrunk script from
[#14610](https://github.com/moq-dev/moq/issues/14610) under
`vectors/cache-oracle/cases/` with no `KNOWN` exemption, add a deterministic
Rust regression that runs in normal `just ci`, and keep `@moq/net` in sync.

Boundaries and non-goals:

- Keep `Rule::Owed` strict; do not loosen `check.rs::complete`, add a `KNOWN`
  entry in `rs/moq-net/tests/integration/cache_oracle/mod.rs`, or weaken
  max-age expiration semantics.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).
- Keep the `Rule::Old` and `Rule::Expired` violations from
  [#14610](https://github.com/moq-dev/moq/issues/14610) in their own sibling
  quests unless implementation proves a shared invariant.

## Plan

### Reproduce and pin

Pin the `Rule::Owed` shrunk script from
[#14610](https://github.com/moq-dev/moq/issues/14610) (`a_cache_changes_no_answer`,
`MOQ_CACHE_SEED=102`, `MOQ_CACHE_CASES=150`) as
`vectors/cache-oracle/cases/warm_relay_widened_live_reset_owed.json`:

- `pace: Quiet`, `relays: 1`, `latency: 0`, `max_age: null`, `capacity: null`.
- Group `0` opens with 1 frame (`Open`), Read 0 fetches group `0` at hop `0`
  (warming the relay with the open group), group `2000` appends (`Whole`),
  Read 1 joins live (`behind: 0`, `history: null`, `max_age: 1 s`,
  `widen: false`), group `4000` appends (`Whole`), `Drain` runs, group `6000`
  appends (`Whole`), and Read 1 updates (`max_age: null`, `widen: true`).

Replay the pinned case on `main` (post-[#14592](https://github.com/moq-dev/moq/pull/14592)
and [#14614](https://github.com/moq-dev/moq/pull/14614)) in two fresh processes
under both default FIFO and `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`, and
check 1-relay and 3-relay warm/cold variants.

### Trace and fix the root cause

Inspect `Report::trace` and the per-link wire exchanges from `wire.rs` to
compare direct, cold, and warm behavior on Read 1 from Step 3 through Step 7:

- Determine why the warm relay opened a Group Stream for open group `0` and
  reset it with `StreamError::Old` while direct and cold relays did not.
  Check whether the warm relay served held open group `0` to Read 1's live
  join before upstream placed `SUBSCRIBE_START` or before the live edge
  (`2000`) arrived, violating the cache invariant in `AGENTS.md` (resolve
  `Live` locally only at a proven boundary: a finished group's `GROUP_END`
  span, `SUBSCRIBE_SKIP`, or upstream `SUBSCRIBE_START`; otherwise ask
  upstream and wait).
- Inspect live-join admission and placement in
  `rs/moq-net/src/model/track/cursor.rs` (`join`, `poll_recv_with`,
  `reoffer`, `reowe`), `rs/moq-net/src/model/track/state/expiry.rs`
  (`joined_at`, `join_start`), `rs/moq-net/src/lite/publisher/run.rs`
  (`Unstarted::start`, `SUBSCRIBE_UPDATE` widening), and
  `rs/moq-net/src/lite/publisher/serve_group.rs` (`settle_reset`,
  `GroupState::Accounted`).
- Separate premature local serving of an unplaced/open group from post-reset
  widening semantics (`serve_group_test.rs::a_stale_unacknowledged_fin_is_never_served_again`
  and `accounting_model.rs` treat a delivered-header reset as final on a
  single subscription). Fix the root cause so the warm relay never burns
  Read 1's one chance at group `0` on a premature live-join stream, or
  otherwise preserves the draft's accounting invariant across direct, cold,
  and warm paths without sending duplicate streams or loosening `Rule::Owed`.

### Guard and check JS parity

- Add a deterministic Rust regression in normal `just ci` that drives the
  exact sequence (open group `0` warmed by a fetch, newer group `2000`
  published, 1 s live join, drain, widen to unbounded `Oldest` with
  `max_age: null`) and fails before the fix without sleeps or random
  scheduling. Assert Read 1 receives group `0` whole with clean `GROUP_END`
  and that legitimate `Old` resets on already-placed live groups still
  behave as specified.
- Inspect the mirrored JS paths in `js/net/src/track.ts`,
  `js/net/src/lite/publisher.ts`, and `js/net/src/lite/subscriber.ts`
  (`cache-oracle.replay.test.ts` bypasses relays, so inspect the code
  directly). Sync any shared logic in the same PR and add a focused JS test
  if the path exists; document any Rust-only distinction with `file:line`
  evidence.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    both with schedule env vars unset and with
    `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (in two fresh processes).
  - `MOQ_CACHE_SEED=102 MOQ_CACHE_CASES=150 just rs test -P sweep -p moq-net --release --features async --test integration -E 'test(=cache_oracle::a_cache_changes_no_answer)'`
  - `just js fast net cache-oracle.replay`, focused Rust/JS tests,
    `just test interop --all`, `just check`, and
    `just api-diff --deny --changed=origin/main`.

## Related

- [#14610](https://github.com/moq-dev/moq/issues/14610) - parent issue owned by [cache-oracle-sweep-bugs](/quest/0.22.0/cache-oracle-sweep-bugs/README.md) until all three rules pass together
- [#14329](https://github.com/moq-dev/moq/issues/14329) - earlier warm-relay live-join held-group regression fixed in #14471
