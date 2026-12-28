# [M] Reconcile SUBSCRIBE_OLD behind an aborted reported-largest successor

## Goal

Resolve the `Rule::Old` failure from
[#14668](https://github.com/moq-dev/moq/issues/14668), where both cold and warm
relays emit `SUBSCRIBE_OLD` for group `0` on a `0 s` `max_age` track after its
only higher successor (group `2000`) aborted and was reported as `Largest Group`
in `SUBSCRIBE_START`. Reconcile the `moq-lite-07` draft expiration rule
(`drafts/draft-lcurley-moq-lite.md:434-439, 895`), the cache oracle's `old_at`
check (`rs/moq-net/tests/integration/cache_oracle/check.rs:1040-1080`), and Rust
(`rs/moq-net`) / JS (`js/net`) without letting Rust/JS diverge from the draft.
Pin the shrunk reproducer script from
[#14668](https://github.com/moq-dev/moq/issues/14668) under
`vectors/cache-oracle/cases/` with no `KNOWN` exemption, and add focused
deterministic regressions.

Boundaries and non-goals:

- Never diverge `rs/moq-net` or `js/net` from `drafts/draft-lcurley-moq-lite.md`
  (`AGENTS.md`: Rust/JS counterparts and drafts change together).
- Do not add a `KNOWN` exemption in
  `rs/moq-net/tests/integration/cache_oracle/mod.rs`.
- Do not break wire monotonicity of `SUBSCRIBE_START.largest` (as documented in
  `TrackRun::largest` at `rs/moq-net/src/lite/publisher/run.rs:2286-2320`: "A
  peer holding more than this names takes the track for another one").
- Keep [#14495](https://github.com/moq-dev/moq/issues/14495) (premature
  send-time `SUBSCRIBE_OLD` when a live successor exists but is too young)
  separate unless proven identical; do not close `#14495` without reproducing
  and pinning its own cases.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).

## Plan

### Reproduce and pin

Pin the shrunk script from [#14668](https://github.com/moq-dev/moq/issues/14668)
(`a_cache_serves_nothing_past_its_max_age`,
`MOQ_CACHE_SEED=102 MOQ_CACHE_CASES=150`):

```json
{"pace":"Quiet","relays":1,"latency":{"secs":0,"nanos":0},"max_age":{"secs":0,"nanos":0},"capacity":null,"twin":false,"history":false,"steps":[{"Append":{"frames":1,"size":16,"end":"Whole","hole":"Skipped"}},{"Append":{"frames":1,"size":16,"end":"Open","hole":"Skipped"}},{"End":{"group":0,"end":"Aborted"}},{"Read":{"hop":0,"read":{"Live":{"behind":{"secs":0,"nanos":0},"history":null,"tune":{"priority":0,"ascending":false,"max_age":{"secs":1,"nanos":0},"widen":false}}}}}]}
```

Verify it fails on `main` in two fresh processes with `Rule::Old` on both relays
(`read 0 Cold hop 1: gave up 0 past 1s, which it never was` and
`read 0 Warm hop 0: gave up 0 past 1s, which it never was`).

### Verified mechanics against the moq-lite-07 draft

1. Group `0` finishes whole (`0..1000` ms) on a `max_age = 0 s` track. Group
   `2000` opens with a frame (`advance_largest` at
   `rs/moq-net/src/model/cache.rs:1738-1744` raises `cache.largest()` to `2000`),
   then aborts (`End::Aborted`).
2. `TrackState::reclaim_aborted` (`rs/moq-net/src/model/track/state/drops.rs:947-975`)
   uncaches group `2000`, so the publisher's own `held_edge`
   (`rs/moq-net/src/model/track/state/expiry.rs:332-345`) sees only group `0`.
   `cache.largest()` stays monotonically at `2000` (unlike `skip_largest` at
   `cache.rs:1756-1767`, an aborted group is not marked skipped).
3. When the live reader (`max_age = 1 s`) joins through a cold or warm relay,
   the publisher's `TrackRun::largest` (`rs/moq-net/src/lite/publisher/run.rs:2286-2320`)
   reports `2000` (`Largest Ended = 0`) in `SUBSCRIBE_START`.
4. The relay's `ServeLoop::apply_starts` (`rs/moq-net/src/lite/subscriber/serve.rs:1590-1620`)
   records `reported_largest = 2000` (`rs/moq-net/src/model/cache.rs:1787-1805`).
5. `TrackState::reported_edge` (`rs/moq-net/src/model/track/state/expiry.rs:347-360`)
   and JS `#reportedEdge` (`js/net/src/track.ts:3172-3217, 6335-6380`) reject
   `reported_largest` only when it was skipped, so `live_edge`
   (`expiry.rs:316-330`) treats `2000` as a presentation edge at `2000 ms`,
   convicting group `0` (`reach = 1000 ms`, behind by `1000 ms >= 0 s` track
   `max_age`) and emitting `SUBSCRIBE_OLD`.

This behavior matches the published `moq-lite-07` draft verbatim:

- `drafts/draft-lcurley-moq-lite.md:434`: "A Group never expires until its
  **successor** (the next higher-start non-reset Group at this hop) has arrived,
  or until upstream reports a later `Largest Group` in `SUBSCRIBE_START` on a
  timed Track; the latest Group never expires."
- `drafts/draft-lcurley-moq-lite.md:437`: "**Timestamp age** is the newest frame
  timestamp of the latest nonempty Group, or the start of the reported `Largest
  Group` when later and not skipped, minus the Group's reach."
- `drafts/draft-lcurley-moq-lite.md:895`: "`Largest Ended = 1` indicates the
  largest Group finished or closed (not aborted)." (Implying `Largest Group` can
  be an aborted group with `Largest Ended = 0`, which a cold relay cannot
  distinguish from an open group on `SUBSCRIBE_START`.)

Meanwhile, `rs/moq-net/tests/integration/cache_oracle/check.rs:686-715, 1040-1080`
(`old_at`) checks only live groups in `truth.groups` (`group.live(at)`) and has
no term for a non-skipped `Largest Group` reported in `SUBSCRIBE_START`.

### Settled path: align the cache oracle with the moq-lite-07 draft

Primary settled path (matching children 10 and 12, where the relays followed the
draft and the oracle missed a wire-specified rule):

- Teach `check.rs::old_at` (and `verdicts` at `check.rs:686-715`) about a
  non-skipped `Largest Group` reported on that hop's upstream `SUBSCRIBE_START`
  by timestamp `at` on a timed track, matching
  `drafts/draft-lcurley-moq-lite.md:434, 437, 895`:
  - Only count a `Largest Group` that upstream actually reported on the wire at
    or before `at` and that was not skipped on the track.
  - Use it only for **timestamp age** (never arrival age, per line 438: "A
    reported `Largest Group` starts none"), and only when its start is greater
    than the group's reach and later than `newest`.
  - Keep `old_at` strict for every case where no live successor and no
    non-skipped reported `Largest Group` justifies the `SUBSCRIBE_OLD` (so
    [#14495](https://github.com/moq-dev/moq/issues/14495) and premature verdicts
    stay caught).
- Verify that existing Rust and JS reported-largest expiry behavior and tests
  (`a_reported_largest_expires_a_held_group` and siblings in
  `rs/moq-net/src/model/track/test/ranges.rs:447-540` and
  `js/net/src/track.test.ts:8373-8525`) remain aligned with the draft and pass
  unchanged.
- Note on the alternative (changing the expiration rule itself): do NOT change
  `reported_edge` or `TrackRun::largest` in isolation. If during review the
  spec decision changes so an aborted `Largest Group` must no longer expire
  earlier groups, update `drafts/draft-lcurley-moq-lite.md:434-439, 895`,
  `rs/moq-net`, and `js/net` together in one PR (preserving `SUBSCRIBE_START`
  monotonicity and `a_reported_largest_expires_a_held_group`).

### Guard and verify

- Pin the shrunk script from `#14668` under `vectors/cache-oracle/cases/` (e.g.,
  `aborted_successor_reported_edge_old.json`) with no `KNOWN` entry.
- Add focused deterministic unit tests in
  `rs/moq-net/tests/integration/cache_oracle/check.rs` (alongside the existing
  `old_at` unit tests at `check.rs:2115-2145`) covering:
  1. A non-skipped `Largest Group` reported in `SUBSCRIBE_START` (including an
     aborted one) permits timestamp-age `SUBSCRIBE_OLD` for a group whose reach
     is at least `max_age` behind it.
  2. A skipped `Largest Group` or one not yet reported by `at`, or an arrival
     age with no timestamp gap, is still rejected by `old_at`.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    under both default FIFO and `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (twice
    in fresh processes).
  - `MOQ_CACHE_SEED=102 MOQ_CACHE_CASES=150` on
    `a_cache_serves_nothing_past_its_max_age` (must pass all 150 scripts cleanly
    with no excused message).
  - `just js fast net track`, `just js fast net cache-oracle.replay`,
    `just check`, and `just api-diff --deny --changed=origin/main`.

## Closes

- [#14668](https://github.com/moq-dev/moq/issues/14668)

## Related

- [#14495](https://github.com/moq-dev/moq/issues/14495) - separate `Rule::Old` issue where the successor exists and is too young (not aborted); keep separate unless proven identical
