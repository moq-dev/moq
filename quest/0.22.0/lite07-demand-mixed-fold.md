# [M] Bound the demand fold per range change across several policies

## Goal

Counting or uncounting one range in a track's demand (`rs/moq-net/src/model/track/demand/ranges.rs`) costs O(log n) whatever policies the audience asks at, so a lite-07 subscriber retuning one of about 8K ranges between two priorities no longer refolds the whole union. Measured before and after with `publisher_update::inflight_retune` (`rs/moq-net/benches/publisher.rs`).

## Plan

Found by [moq-dev/moq#11523](https://github.com/moq-dev/moq/pull/11523), which bounded the lite-07 publisher's own work per SUBSCRIBE_UPDATE.

- With more than one policy counted, `Ranges::add` and `Ranges::remove` hold the folded union and `Ranges::moved` refolds it on every change, at the union's length: 8K disjoint one-group time ranges spend about 29.5M of the 42.5M instructions `inflight_retune[8192]` costs per update.
- Keep the cross-policy fold incremental instead: per policy, the spans not covered by the policies above it, maintained as one policy's union moves (the treap already answers a range-minimum per change), so a change touches the boundaries it moves in its own and lower policies.
- Keep the module's existing tests and the `verify-subscribe` demand-folding model passing; add a cost counter test that one retune across two policies touches O(log n) nodes.

Public API: none. Wire: none.

## Related

- [Bound the ranked pick per read across a lite-07 subscription's ranges](/quest/0.22.0/lite07-ranked-pick-cost.md) - the other cost a mixed-policy retune pays
