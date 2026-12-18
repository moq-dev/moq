# [M] Pace flight read-ahead under cache pool debt

## Goal

Under tight cache pools, flight writers pace read-ahead against pool debt so flights stop shedding their own unread fronts and re-fetching frames from upstream, without letting slow readers pin pool memory.

Non-goals: pinning Tier-0 unread frames on flights, adding a fixed per-group flight count cap, or changing wire formats.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12374](https://github.com/moq-dev/moq/issues/12374)): ✅ dynamically pace flight fill read-ahead under pool debt (shrinking how far a flight's writer may run ahead of its fastest rider when the pool is in debt, mirroring dynamic `ADMIT` from [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988)) without letting slow readers pin memory (rejected: Tier-0 unread pinning, Close).

Found by the two-relay mixed-workload measurement (`test/mixed-cache`, `just test mixed-cache --scenario tight` in [PR #12299](https://github.com/moq-dev/moq/pull/12299)): with a 24 MiB edge pool below combined live tails, `TrackState::pay_debt` (`rs/moq-net/src/model/track/state.rs:3506-3516`) sheds flights with plain `group::Handle::shed`, which sheds unread frames off the front of a flight whose own upstream writes arrive at network speed and owe the debt. In one 60 s run, 53 of 75 flights replaced a flight shed out from under its rider (`aboard=true`), adding ~7% extra upstream bandwidth (`379.5` vs `354.7 Mbit/s`).

Approach:
- Dynamically shrink a flight writer's ahead budget relative to its fastest rider when the cache pool is in debt (or near capacity), mirroring dynamic `ADMIT` from [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988), so flight fills naturally backpressure upstream instead of writing ahead into pool debt that `pay_debt` immediately sheds from the flight's own unread front.
- Keep "readers pin nothing" intact: when the pool is oversubscribed even with tight read-ahead, flights remain sheddable under debt rather than pinning unbounded memory per slow rider.
- Mirror any shared pacing contract if `@moq/net` exhibits the same behavior on flights, or confirm JS flights' pool/pacing model and document parity.
- Add the deterministic unit repro from [#12374](https://github.com/moq-dev/moq/issues/12374) (writing a flight 200 frames ahead of a rider in a 4 MiB pool and asserting the rider finishes without re-boarding a second flight), and re-measure `just test mixed-cache --scenario tight` (once [dynamic-tail](/quest/0.22.x/unbounded-groups/dynamic-tail.md) lands) to record before/after `aboard=true` re-flight counts and edge ingress bandwidth in `## Validation`.

Public API: none. Wire: none.

## Closes

- [#12374](https://github.com/moq-dev/moq/issues/12374)

## Related

- [Unbounded groups](/quest/0.22.x/unbounded-groups/README.md) - parent epic owning flights, fastest-reader pacing, and the "readers pin nothing" invariant
- [Two-relay mixed-workload measurement of the tiered live-group cache](/quest/0.22.x/unbounded-groups/dynamic-tail.md) - measurement harness (`test/mixed-cache`) that uncovered this ([PR #12299](https://github.com/moq-dev/moq/pull/12299))
