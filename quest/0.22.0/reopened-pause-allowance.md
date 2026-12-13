# [S] Keep a reopened pace gate within its allowance

## Goal

A group stream whose pace gate closes again after nobody was owed its group (a cursor widens back onto a group every cursor passed over, or a new reader picks up a group its readers left) never reserves more than its slot's allowance from the session's paused budget, so it cannot push a later stream's pause past the cap. `ReceiveCreditReopen.cfg` checks `ChargedAllowance`, and `EveryPauseFits` either holds there or is replaced by a rule saying which pauses may be refused.

## Plan

- `rs/moq-net/verify/credit/ReceiveCreditReopen.cfg` reproduces it: with `Reopen`, `ChargedAllowance` and `EveryPauseFits` fail, while `Books`, `WithinWindow`, `PausedWithinCap`, and `Ends` hold. While its gate was open, the stream was granted a whole stream window (`Pace::room` is None), and granted credit cannot be taken back.
- Recommended: `Budgeted::pause` refuses a charge past the slot's allowance, so a reopened stream reads on, which costs only the reopening reader the group's start, instead of making a well-behaved stream read on later.
- Rejected so far: making a pass-over permanent per group, which would also stop pacing a group a new reader picks up from a cache that still holds its start.

## Related

- [moq-dev/moq#9877](https://github.com/moq-dev/moq/pull/9877) - added pass-over and the `Reopen` config
