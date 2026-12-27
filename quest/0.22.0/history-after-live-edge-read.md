# [M] Allow independent Range::ALL history reads after a finished Start::LATEST read

## Goal

An independent `Range::ALL` subscription after a finished `Range::from(Start::LATEST)` read delivers every retained group on `moq-lite-06` and `moq-transport`, including passthrough tracks, prewarmed relays and mixed publisher protocols.

- Fix the shared Rust and JS track models. Preserve the live `fills_from_start` rule, finite reader budgets and `Start::LATEST` placement.
- Cover direct connections, cold or prewarmed lite relays and two IETF hops with the full history already cached at the relay.
- For sparse FETCHes across two IETF hops, [Step 1](/quest/0.22.0/ietf-two-hop-sparse-fetch-tail.md) covers cold drafts 18/23 and draft 22 warmed only by `Start::LATEST`. [Step 2](/quest/0.22.x/ietf-draft22-sparse-fetch-tail-publish.md) covers cold drafts 20/22.

## Plan

Decided 2026-12-27: ✅ Option (a) lifts the prior-start floor on an ended copy only for runs whose reader asked for unlimited history. Check the unclamped `drift.asked` in Rust and `drift.named` in JS. Keep `drift.budget` for expiry because it includes the publisher's max age. In `TrackState::unfed`, stop waiting for a re-offer once the final key is known. Clearing the start for everyone or widening the exception to finite budgets would let finite readers request excluded history on scale-less copies.

### Why the prefix disappears

On an IETF live join with no explicit start, `track.start_at(largest.group)` records `FeedStart::Declared` (`rs/moq-net/src/ietf/subscriber/plan.rs:1848-1851`). A later `Start::Oldest` reader names no earlier key, so the model treats the prefix as unasked.

On `lite-06`, `rs/moq-net/src/lite/subscriber/serve.rs:1258-1260, 1620-1630` sets `fills_from_start` and records the limited start with `start_limited`. After `SUBSCRIBE_END` the copy can still fill history but no update can re-offer it. Keep the wire setup intact and correct how the model interprets the saved start.

### 1. Apply the same rule across Rust readers

The `miss.rs` locations below refer to the [merged baseline](https://github.com/moq-dev/moq/commit/e1a7e00bb3447644d0118d720d27efbafadb09d0). [#14384](https://github.com/moq-dev/moq/pull/14384) subsequently added a partial fix to `Misses::judge` on main. Reuse that check across the other sites.

- In `Misses::judge` (`rs/moq-net/src/model/track/miss.rs:1850-1861`), when the existing rule would exclude `0..start` and `state.final_key().is_some()`, inspect `drift.asked.runs(0..start)`. Keep runs asking for `Duration::MAX` eligible for fills below the declared or limited start. Remove only the finite runs. Keep the live rule intact.
- In `Misses::judge_arrivals` (`miss.rs:2024-2031`), return `false` whenever `start > 0 && first < start` and any run in `first..start` is still unasked. A finite run that remains excluded requires full judgement even beside an unlimited run on an ended feed.
- In `TrackState::fills_below` (`miss.rs:3242-3250`) and `Subscriber::owes` (`subscriber.rs:766-795`), use the same reader budget per run. A bounded or ordered read must wait for eligible history even before its fill is queued. One unlimited run must never open a finite neighbor.
- In `TrackState::unfed` (`miss.rs:3437`), use `reoffered = self.data.upstream.fills_from_start && !fetch && self.final_key().is_none()`. An ended `lite-06` copy can still be draining its final group when the stale prefix needs a fill.
- Leave `TrackState::join_start` (`rs/moq-net/src/model/track/state/expiry.rs:752-777`) unchanged. The lite publisher passes `Duration::MAX` even for finite unplaced live joins (`rs/moq-net/src/lite/publisher/run.rs:178, 601`). Lowering that start could trigger `SUBSCRIBE_DROP` for retained groups.

### 2. Mirror in `@moq/net`

- JS IETF already sets `resolved: live && ok.largest !== undefined` (`js/net/src/ietf/subscriber.ts:1977-1981`). In `#fillFloor` (`js/net/src/track.ts:5155-5170`), changed demand can invalidate `served.requested === this.#requestedStart()` at line 5167. On `lite-06`, `wire.starts.fillsFromStart` returns the start even earlier at line 5161. Lift either restriction only for an ended copy and an unlimited run.
- At the fill probe (`#probe` in the original analysis, implemented by `#askFills` at `js/net/src/track.ts:7680`), split by unclamped `drift.named` before applying the floor. Only a run asking for `NO_MAX_DELAY` qualifies. Applying one lower bound to the whole window can hide the eligible prefix. The separate `drift.budget` is clamped by `info.maxAge` (`track.ts:6114-6119`).
- Use the unclamped `this.#window.budget()` on the affected runs in `#fillsBelow` (`track.ts:7943-7947`) and `#yetToAsk` (`track.ts:7953-7963`). Preserve `joinFloor` (`track.ts:2794, 6331`) for finite live joins.

### 3. Verification

- Extend the Rust and JS widened max-age and track-model tests. Leave the catalog open and finish 200 groups of 5 frames at 200 ms intervals, keys `60_000_000..=99_800_000`, with unlimited retention. Await `answered()` and `finished()` on a `Start::LATEST` reader, drop it and read a fresh ordered `Range::ALL` to EOF. Require all 1,000 frames on timed and passthrough tracks.
- Test direct viewer hops on `moq-lite-06`, `moq-transport-18`, `moq-transport-22` and a `moq-lite-07` control. Repeat with a lite-07 publisher behind cold and prewarmed relays, lite-06 publishing to lite-06/07 viewers, and a fully prewarmed draft-22 relay between two draft-22 peers.
- Repeat `Start::LATEST` then `Range::ALL` on a finished 5-second track with finite publisher `info.max_age = Some(10s)`. All groups are fresh. Require the entire prefix for the unlimited reader even though its effective budget is 10 seconds. Pair it with a finite reader asking for 10 seconds whose prior floor still applies. This distinguishes `drift.asked` / `drift.named` from identical clamped `drift.budget` values.
- Exercise mixed finite and unlimited runs, ordered reads before the first fill, and a final group still draining on `lite-06`. Verify the eligible prefix is requested without a re-offer and the finite run stays bounded.
- Verify `Start::LATEST` still yields only the final 5 frames and finite joins on live and ended copies do not rewind. Keep `a_fresh_reader_fills_nothing_below_its_start` and `no_fill_below_a_start_resolved_from_the_budget` passing. A finite lite-07 join over an ended IETF copy must leave retained history available without a spurious `SUBSCRIBE_DROP`.
- Run `just ci`, `just test js-peers` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Closes

- [#14422](https://github.com/moq-dev/moq/issues/14422)

## Related

- [/quest/0.22.0/ietf-two-hop-sparse-fetch-tail.md](/quest/0.22.0/ietf-two-hop-sparse-fetch-tail.md) - cold draft-18/23 and join-fill gap handling
- [/quest/0.22.x/ietf-draft22-sparse-fetch-tail-publish.md](/quest/0.22.x/ietf-draft22-sparse-fetch-tail-publish.md) - cold draft-20/22 publisher follow-up
- [#14384](https://github.com/moq-dev/moq/pull/14384) - MPEG-TS export work with the partial Rust check
- [#14274](https://github.com/moq-dev/moq/pull/14274) - finite live-join cutoff on local history handlers
- [#14297](https://github.com/moq-dev/moq/pull/14297) - reopening folded old groups on widening
- [#14336](https://github.com/moq-dev/moq/pull/14336) - lite-07 start placement fixes
