# [M] Bound the ranked pick per read across a lite-07 subscription's ranges

## Goal

A lite-07 publisher whose ranges rank groups at more than one policy picks its next group (`Pick::Ranked`) at a cost independent of how many ranges are live, so a subscriber holding about 8K ranges at two priorities cannot make every cursor read cost a walk over all of them. Measured before and after with `publisher_update::inflight_retune` (`rs/moq-net/benches/publisher.rs`) and a ranked-read bench swept over the range count.

## Plan

Found by [moq-dev/moq#11523](https://github.com/moq-dev/moq/pull/11523), which bounded the lite-07 publisher's own work per SUBSCRIBE_UPDATE.

- `TrackRun::poll_track` reads with `Admit::Best` whenever the ranges rank at more than one policy, and `Cursor::best_unread` (`rs/moq-net/src/model/track/cursor.rs`) then calls `first_unread` once per live range on every read: about 11M of the 42.5M instructions `inflight_retune[8192]` costs per update, and the same on every read between updates.
- Index the ranges by rank instead (priority, then order), asking `first_unread` of the best-ranked ranges first and stopping once no lower-ranked range can beat the best found; ranges of one policy share a merged run, so they can be asked as one.

Public API: none. Wire: none.

## Related

- [Stop the ranked read rescanning a stale live backlog per group](/quest/0.22.x/ranked-stale-scan.md) - the per-range half of the same read's cost
- [Bound the demand fold per range change across several policies](/quest/0.22.0/lite07-demand-mixed-fold.md) - the other cost a mixed-policy retune pays
