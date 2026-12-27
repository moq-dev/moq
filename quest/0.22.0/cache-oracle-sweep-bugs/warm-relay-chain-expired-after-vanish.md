# [M] Stop warm relay chains from serving zero-max-age groups after publisher vanish

## Goal

Determine whether the `Rule::Expired` failure from
[#14610](https://github.com/moq-dev/moq/issues/14610) (`max_age = 0 s`,
`Vanish`, three relays at `21 ms` latency, bounded read `Range(Time(5)..=5)`
at hop `2` receiving group `0` while a cold relay refuses) is a real
expired-group leak across hops or a coarse arrival-timestamp measurement
error in `world.rs::sample`, and fix the proven root cause. Pin the shrunk
script under `vectors/cache-oracle/cases/` with no `KNOWN` exemption, add a
deterministic Rust regression in normal `just ci`, and sync `@moq/net` if
product logic changes.

Boundaries and non-goals:

- Keep `Rule::Expired` strict in
  `rs/moq-net/tests/integration/cache_oracle/check.rs`; do not weaken
  `unexpired`, `fresh`, or `lapsed` thresholds or add a `KNOWN` entry. A
  precise arrival-timestamp fix in `world.rs::sample` is allowed only if the
  wire trace proves group `0` never outlived `max_age = 0 s` at any hop.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).
- Keep [#14498](https://github.com/moq-dev/moq/issues/14498) (warm-relay
  `Rule::Expired` after finished-track read and its 2-relay zero-`max_age`
  comment) separate unless implementation proves a shared root cause; do not
  close [#14498](https://github.com/moq-dev/moq/issues/14498) without
  reproducing and pinning its own cases.

## Plan

### Reproduce and pin

Pin the `Rule::Expired` shrunk script from
[#14610](https://github.com/moq-dev/moq/issues/14610)
(`a_racing_cache_stays_lawful`, `MOQ_CACHE_SEED=104`,
`MOQ_CACHE_CASES=150`) as
`vectors/cache-oracle/cases/warm_relay_chain_expired_after_vanish.json`:

- `pace: Racing(4 ms)`, `relays: 3`, `latency: 21 ms`, `max_age: 0 s`,
  `capacity: null`.
- Group `0` appends (`Whole`), `Vanish` drops the publisher's track, Read 0
  at hop `0` asks `Range(Oldest..=0)`, two post-vanish `Append` steps elapse
  8 ms, and Read 1 at hop `2` asks `Range(Time(5)..=5)`.

Replay the pinned case on `main` (post-[#14592](https://github.com/moq-dev/moq/pull/14592),
which changed `mark_unfed_lapsed` in `rs/moq-net/src/model/track/state/expiry.rs`
and `js/net/src/track.ts`) in two fresh processes under both default FIFO
and `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`, and across a 1-relay and
3-relay seed matrix. Confirm whether `#14592` changed reproduction under
FIFO or random/probe schedules before modifying code; retain the pinned
vector either way.

### First exclude oracle arrival-timestamp error, then trace product expiry

Before modifying any relay code, compare group `0`'s actual wire arrival
instant at each warm relay (`hop 0`, `hop 1`, `hop 2`) against Read 1's
delivery instant using `Report::trace` and `wire.rs`:

- `World::sample` (`rs/moq-net/tests/integration/cache_oracle/world.rs:641`)
  records every group arrival during a step at the step's start `from`. The
  final drain step lasts `QUIET * 2` (`4 s`). `check.rs::unspent` (line
  1159) then requires `at < arrived + max_age + 500 ms` (`from + 500 ms`
  when `max_age = 0 s` and the vanished track has no feed). Because Read 1
  starts ~20 ms in and crosses three warm relays plus its viewer link at
  `21 ms` per hop for connect, track info, subscribe, and group delivery, a
  group that was never held past `0 s` can still be delivered past
  `from + 500 ms` while the cold relay refuses only because the publisher
  vanished before its fresh chain finished connecting.
- If the wire trace proves group `0` never outlived `max_age = 0 s` at any
  hop (only `world.rs::sample` back-dated its arrival to `from`), fix
  `world.rs::sample` (and `wire.rs` if needed) to record each group's exact
  wire arrival instant instead of altering correct relay code, and add a
  focused unit test on `check.rs`/`world.rs` arrival timing.

If any warm relay actually held and served group `0` past `max_age = 0 s`,
find the first hop that did so and inspect every transition along the
unfed/closed-copy expiry path:

- `rs/moq-net/src/model/track/state/expiry.rs`:
  - `TrackState::expire` (lines 166–170): when `cache.track()` is `None`
    (the copy closed/aborted after `Vanish`), `expire` checks only
    `archive_expired(key)` and returns `false`; its caller in
    `rs/moq-net/src/model/track/subscriber.rs` (lines 638–649) then marks
    `kept = Some(key)` and serves the expired group anyway.
  - `TrackState::unfed_expired` (line 12): checks `slot.arrived < opened`
    and `!self.fill_held(key)`. Under `Racing(4 ms)` with `latency: 21 ms`,
    check whether Read 1's `opened` timestamp precedes or equals
    `slot.arrived` at an intermediate hop or whether `upstream.fed` still
    covers group `0` while Read 0's bounded upstream subscription tears down
    after `Vanish`.
  - `TrackState::lapsed` (line 101) and `lapses_below` (line 33): verify
    zero-`max_age` behavior when a copy becomes unfed or closed after
    `Vanish` with no successor group.
- `rs/moq-net/src/model/track/producer.rs::TrackWeak::answers` (line 2970)
  and `rs/moq-net/src/model/track/state/lifecycle.rs::holds_read` (line
  979): check whether a vanished/closed copy on hop `0`–`2` (or the
  publisher's closed `TrackWeak`) still answers a bounded read after
  `max_age = 0 s` elapsed, and why `Range(Time(5)..=5)` matched group `0`
  (whose `GROUP_END` is `1`) while racing `Vanish`.
- Fix the root cause so a warm relay copy whose upstream vanished or whose
  unfed group outlived `max_age` never serves that group to a new read past
  `max_age`, without breaking legitimate fresh hits within `max_age`,
  finished-track reads that remain valid, or cold/warm agreement.

### Guard and check JS parity

- Add a deterministic Rust regression in normal `just ci` exercising a
  zero-`max_age` (and finite-`max_age` just-inside / just-outside) warm
  relay copy after upstream vanishes or closes while a bounded read races
  across hops. Show it fails before the fix without random scheduling or
  sleeps, and verify a fresh hit within `max_age` still succeeds.
- Inspect the mirrored JS paths in `js/net/src/track.ts` (`#unfedExpired`,
  `#markUnfedLapsed`, `#lapsed`, `#holdsRead`, `#expireUnfed`) and
  `js/net/src/lite/subscriber.ts` / `publisher.ts`
  (`cache-oracle.replay.test.ts` bypasses relays, so inspect the code
  directly). Sync any shared logic in the same PR and add a focused JS test
  wherever the path exists; document any Rust-only distinction with
  `file:line` evidence.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    both with schedule env vars unset and with
    `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (in two fresh processes).
  - `MOQ_CACHE_SEED=104 MOQ_CACHE_CASES=150 just rs test -P sweep -p moq-net --release --features async --test integration -E 'test(=cache_oracle::a_racing_cache_stays_lawful)'`
  - `just js fast net cache-oracle.replay`, focused Rust/JS tests,
    `just test interop --all`, `just check`, and
    `just api-diff --deny --changed=origin/main`.

## Related

- [#14610](https://github.com/moq-dev/moq/issues/14610) - parent issue owned by [cache-oracle-sweep-bugs](/quest/0.22.0/cache-oracle-sweep-bugs/README.md) until all three rules pass together
- [#14498](https://github.com/moq-dev/moq/issues/14498) - separate warm-relay `Rule::Expired` issue (including a 2-relay zero-`max_age` racing witness); keep separate unless proven to share a single cause
