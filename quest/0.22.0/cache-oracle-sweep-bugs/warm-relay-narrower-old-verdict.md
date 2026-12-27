# [S] Name a reader's own max age when forwarding a track-bounded SUBSCRIBE_OLD

## Goal

When a warm relay on a track with a finite publisher `max_age` (such as
`0 s`) caches an upstream `SUBSCRIBE_OLD` verdict judged for an earlier
narrower live reader (e.g., `1 s`), a later reader settled by that cached
verdict through `track.max_age` must never be sent a `SUBSCRIBE_OLD` whose
`max_age` is narrower than the reader's own asked budget (`Rule::Old`): a
live-only wider reader (e.g., `3 s`) receives `SUBSCRIBE_OLD` naming at least
its own asked budget (`>= 3 s`), and any key covered by an unlimited history
range (or a reader with no finite `max_age`, such as Read 1's `history: 0`
range in [#14610](https://github.com/moq-dev/moq/issues/14610)) receives
`SUBSCRIBE_DROP` instead of a narrowed `SUBSCRIBE_OLD`. Pin the shrunk script
from [#14610](https://github.com/moq-dev/moq/issues/14610) under
`vectors/cache-oracle/cases/` with no `KNOWN` exemption, add deterministic
Rust and JS regressions, and sync both `rs/moq-net` and `js/net`.

Boundaries and non-goals:

- Keep point-in-time `Rule::Old` strict in
  `rs/moq-net/tests/integration/cache_oracle/check.rs`; do not weaken
  `*max_age >= asked` or add a `KNOWN` entry.
- Do not change the public API or wire format (`phase = "additive"`,
  `just api-diff --deny --changed=origin/main` passes).
- Keep [#14495](https://github.com/moq-dev/moq/issues/14495) (premature
  send-time `SUBSCRIBE_OLD` and no-budget verdicts) separate unless proven
  identical; do not close [#14495](https://github.com/moq-dev/moq/issues/14495)
  without reproducing and pinning its own cases.

## Plan

### Reproduce and pin

Pin the `Rule::Old` shrunk script from
[#14610](https://github.com/moq-dev/moq/issues/14610)
(`a_cache_serves_nothing_past_its_max_age`, `MOQ_CACHE_SEED=102`,
`MOQ_CACHE_CASES=150`) as
`vectors/cache-oracle/cases/warm_relay_narrower_old_verdict.json`:

- `pace: Quiet`, `relays: 1`, `latency: 0`, `max_age: 0 s`, `capacity: null`.
- Groups `0` (`Whole`), `2000` (`Closed`), and `4000` (`Whole`) append;
  Read 0 joins live (`behind: 0`, `history: null`, `max_age: 1 s`);
  Read 1 joins live (`behind: 0`, `history: group 0`, `max_age: 3 s`).
- Verify it fails on `main` in two fresh processes with `Rule::Old`
  (`gave up ... with max age 1s, narrower than the reader's 3s`).

### Fix stale-verdict naming when a track max age settles a wider reader

Verified root cause across Rust and JS:

- In `rs/moq-net/src/model/track/expiry.rs::settles` and
  `rs/moq-net/src/model/track/state/expiry.rs::next_settled_drop`,
  `Drift.budget` is clamped to `state.max_age_bound()` (`0 s`). When Read 0
  caches upstream's `Hole::Old { max_age: Some(1 s) }` in
  `state.data.drops.map`, Read 1's clamped budget is `0 s <= 1 s`. Note that
  `Window::budget` (`rs/moq-net/src/model/subscription/window.rs:790`) gives
  keys covered by Read 1's open history range (`0` and `2000`) an asked
  budget of `Duration::MAX` (unlimited), while a live-only `3 s` reader has
  an asked budget of `3 s`; both clamp to `0 s` under `track.max_age = 0 s`.
- `rs/moq-net/src/model/track/cursor.rs` (drop-forwarding into
  `record.pending`, around lines 904–926) and
  `rs/moq-net/src/model/track/subscriber.rs::next_settled_drop` forward the
  cached `Hole::Old { max_age: Some(1 s) }` unchanged.
- `rs/moq-net/src/lite/subscribe.rs::SubscribeResponse::given_up` (lines
  1511–1522) emits `hole.stale_budget()` (`1 s`) directly because Read 1
  still carries a finite `3 s` live join (`asked = Some(3 s)`), violating
  `check.rs::verdicts` (`*max_age >= asked`) even though the cached verdict
  only settled the reader because `1 s` already met or exceeded the
  publisher's `max_age` (`0 s`).
- `js/net/src/track.ts` (`givenUp` / `settled`, around lines 1728 and
  10378) and `js/net/src/lite/subscribe.ts::givenUp` (line 1958,
  `hole.maxAge ?? asked`) mirror the exact same behavior.

Fix both Rust and JS in the same PR:

- When a cached `Hole::Old { max_age: Some(cached) }` settles a reader
  through `state.max_age_bound()` (so `cached` is past the publisher's own
  `max_age`, making it final for every wider reader) and the reader's own
  asked budget over that run is wider than `cached`, re-name the reported
  verdict using the reader's per-run asked budget through
  `state.stale_name(...)` (mirroring `Drift::named_for(key, Stale::MaxAge)`
  and `TrackState::stale_name` for locally judged drops). For keys covered
  by an unlimited history range (`asked = Duration::MAX`), `stale_name(MAX)`
  stays `Duration::MAX`, `max_of` returns `None`, and `given_up` emits
  `SUBSCRIBE_DROP` (matching the draft's `Publisher Max Age` cause table);
  for keys covered only by a wider finite live join (e.g., `asked = 3 s`),
  `stale_name(3 s)` names `3 s` and `given_up` emits `SUBSCRIBE_OLD(3 s)`.
- Preserve the inverse invariant: when a cached `Hole::Old { max_age: Some(cached) }`
  is strictly below `track.max_age` (or when `track.max_age` is `None`), a
  wider reader is NOT settled by it and must still ask upstream; never widen
  a verdict upstream did not prove past the publisher's `max_age`.
- Audit all call sites forwarding cached `drops.map` stale holes in Rust
  (`cursor.rs`, `subscriber.rs::next_settled_drop`, `lite/publisher/run.rs::hole`,
  `lite/subscribe.rs::given_up`, and `model/resume/`) and JS
  (`js/net/src/track.ts`, `js/net/src/lite/publisher.ts`,
  `js/net/src/lite/subscribe.ts`, `js/net/src/resume.ts`).

### Guard and verify

- Add deterministic Rust and JS unit tests covering:
  1. Track `max_age = 0 s`: `1 s` live reader caches `SUBSCRIBE_OLD(1 s)`,
     followed by Read 1's `#14610` shape (`3 s` live join + open history
     range from group `0`) -> keys covered by the history range emit
     `SUBSCRIBE_DROP` (never a `1 s` `SUBSCRIBE_OLD`).
  2. Track `max_age = 0 s`: `1 s` live reader caches `SUBSCRIBE_OLD(1 s)`,
     followed by a live-only `3 s` reader (no history range) -> emitted
     `SUBSCRIBE_OLD` names `>= 3 s` (never `1 s`).
  3. Track `max_age = 1 s`: `2 s` live reader caches `SUBSCRIBE_OLD(2 s)`,
     followed by a live-only `5 s` reader -> emitted `SUBSCRIBE_OLD` names
     `>= 5 s`.
  4. Track `max_age = 5 s`: `1 s` live reader caches `SUBSCRIBE_OLD(1 s)`,
     followed by a live-only `3 s` reader -> `3 s` reader is NOT settled by
     `1 s` and asks upstream.
  5. Reader with no finite `max_age` on a `max_age = 0 s` track -> receives
     `SUBSCRIBE_DROP`, never `SUBSCRIBE_OLD`.
- Verify:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
    both with schedule env vars unset and with
    `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1` (in two fresh processes).
  - `MOQ_CACHE_SEED=102 MOQ_CACHE_CASES=150 just rs test -P sweep -p moq-net --release --features async --test integration -E 'test(=cache_oracle::a_cache_serves_nothing_past_its_max_age)'`
  - `just js fast net cache-oracle.replay`, focused Rust/JS tests,
    `just test interop --all`, `just check`, and
    `just api-diff --deny --changed=origin/main`.

## Related

- [#14610](https://github.com/moq-dev/moq/issues/14610) - parent issue owned by [cache-oracle-sweep-bugs](/quest/0.22.0/cache-oracle-sweep-bugs/README.md) until all three rules pass together
- [#14495](https://github.com/moq-dev/moq/issues/14495) - separate point-in-time `SUBSCRIBE_OLD` accounting issue; keep separate unless proven to share a single cause
