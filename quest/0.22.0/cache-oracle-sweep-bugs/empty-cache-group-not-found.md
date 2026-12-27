# [M] Deliver the whole group through a zero-capacity relay chain

## Goal

A bounded `Time(16)..=16` read through three warm relays with `capacity = 0`
receives the publisher's one frame and clean group end exactly once, even
when a live reader joins the middle relay. The original script's `Fetch 48`
at hop 2 must also return its whole group and finish. Keep the existing cache
budget, public API and wire format.

## Plan

Decided 2026-12-26 (afk, /quest-afk): track the missing payload separately
from the hang fixed by [#14499](https://github.com/moq-dev/moq/pull/14499).
The subscription can already finish successfully while the group fails.

### Reproduce both reads

Pin the five steps from [#14507](https://github.com/moq-dev/moq/issues/14507)
as `vectors/cache-oracle/cases/empty_cache_group_not_found.json`. Keep the
16 ms racing pace, 25 ms links and all three relays. After groups `0` (open),
`16` and `32` (whole), read 0 starts at 48 ms on hop 2, followed by the live
join on hop 1. After the hang fix, 44 of 400 random schedules gave the warm reader
`frames: []` and `Failed("Stream(NotFound)")` for group `16` (`Rule::Owed`).

Also replay the [original 21 steps](https://github.com/moq-dev/moq/issues/14365#issuecomment-8110077918)
as a temporary case in the same directory. `MOQ_CACHE_SEED=1011` generated
the script. Its second fetch (read 2 at 144 ms, `group: 14` modulo four
starts) asks for group `48` and went unanswered in 4 of 400 schedules.
On [the planning base](https://github.com/moq-dev/moq/commit/3ca42660b60640c99a08d0ed74a9fa155830e661),
seed `4` reproduced the empty group in both scripts and seeds `259` and `307`
left read 2 with `groups: [], end: None`. Trace both failures before assuming
they share a cause.

### Locate and fix the first lost frame or request

Compare direct, cold and warm answers in `Report::trace` and the per-link
exchanges decoded by `wire.rs` in `rs/moq-net/tests/integration/cache_oracle/`.
For each hop correlate the request and start, group header, frame 0, eviction,
fill, reset or verdict, and group end. `world.rs::receive` records delivery
before reading any frames. Find the first hop that loses an owed read.

- In `rs/moq-net/src/model/track/`, follow `Misses::judge` and `next_filled`
  through `state/shedding.rs::evict_for_debt` and the fill's `Outcome`.
  Check `CachedFetch::poll_answer` for the exact fetch. Distinguish losing a
  cache entry before pickup from losing frame 0 after handing out a reader.
- In `rs/moq-net/src/lite/`, follow `publisher/run.rs::serve` marking the
  key served through `publisher/serve_group.rs` writing the header, frames
  and end. On receipt check `subscriber/state.rs` and `ingest.rs` against
  `ServeLoop::take_fill` in `subscriber/serve.rs`. Whole groups can ride a
  shared range fill. A reader recovering a shed frame via
  `rs/moq-net/src/model/group/consumer.rs::poll_flown` can need a one-shot
  `SubFillRun` in `subscriber/sub_fill.rs`. Check which reader still owns
  demand when control FIN races the group stream.
- Repair the transition that loses demand or payload. Keep the existing
  bounded recovery path alive for the reader until delivery or a legitimate
  refusal. Preserve real drops, skips, expiry and cancellation. Never branch
  on the error, synthesize a verdict or clean end, retain unbounded copies,
  or loop on a fill the cache cannot hold.

### Guard the fix

- Add a deterministic Rust regression in normal `just ci`. Drive the failing
  event order explicitly with mock streams or controlled polls, and show it
  fails before the fix without random scheduling or sleeps. Assert the read
  starts at frame 0, returns the publisher's 16 bytes at timestamp `16`,
  reaches `GROUP_END(17)` and completes. Check that a real upstream refusal
  still yields no fabricated whole group. Guard any independent fetch defect
  with its own deterministic test.
- Inspect `js/net/src/track.ts` (`#evict`, `flightsOf`, `#askRun`),
  `js/net/src/lite/publisher.ts` (`#serveGroup`) and
  `js/net/src/lite/subscriber.ts` (`#fly`, `#readFetchSubscribe`, group
  receipt). The JS pool in `cache.ts` has no Rust-style capacity setting and
  `cache-oracle.replay.test.ts` bypasses relays. Fix shared logic in
  `@moq/net` in the same PR and add a focused JS test wherever the path
  exists. Document any Rust-only distinction with source evidence.
- Before and after the fix, run
  `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
  with the schedule variables unset, then with `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1`
  and each `KIO_SIM_SEED` of `4`, `6`, `15`, `23`, `29`, `35`, `259` and `307`.
  Require both cases to pass, especially `Fetch 48` on `259` and `307`.
  Verify actual payloads and ends since `Report::gave_up` in `check.rs`
  can excuse a missing group after a viewer receives a drop or expiry
  verdict. Compare failures by case against the base. Seeds `4` and `307`
  also failed [`widened_beside_an_aborted_group`](https://github.com/moq-dev/moq/issues/14203)
  during planning. Add no `KNOWN` entry, JS exclusion or oracle relaxation.
- Remove the temporary case. Run `just js fast net cache-oracle.replay`,
  the focused tests, `just ci` and `just api-diff --deny --changed=origin/main`.
  Run `just test interop --all` for changes to the mirrored Lite behavior.

## Closes

- [#14507](https://github.com/moq-dev/moq/issues/14507)

## Related

- [#14365](https://github.com/moq-dev/moq/issues/14365) - the parent epic owns the four original regressions and their final sweep
