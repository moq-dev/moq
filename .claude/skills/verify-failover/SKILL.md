---
name: verify-failover
description: Model-check multi-hop relay failover (`rs/moq-net/verify/failover/FailoverChain.tla`) with TLA+. Use when changing front switching, track finish, resume/backfill, mid-read recovery, or route-health standbys across relays in `rs/moq-net`.
paths:
  - "rs/moq-net/**"
---

# Verify failover along a relay chain

`rs/moq-net/verify/failover/FailoverChain.tla` checks that one track read by a client through a chain of relays ends cleanly and whole while relays die, switch routes, recover groups mid-read, and move a track whose route stalled to their standby's. Its header states the model and scope; each rule and `.cfg` carries its own comment. `Settles` is TLC's deadlock check: every path must end with the read over (`Finished`), or waiting on routes that all cross a stalled hop (`Stuck`). A step still enabled hides a hang from it, so a config whose relays may still die checks no hang a death would end.

## Run

```sh
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla -config rs/moq-net/verify/failover/Leave.cfg
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla -config rs/moq-net/verify/failover/Deaths.cfg
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla -config rs/moq-net/verify/failover/Standby.cfg
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla -config rs/moq-net/verify/failover/Return.cfg
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla -config rs/moq-net/verify/failover/EndedRead.cfg
quest gate just rs tla moq-net/verify/failover/FailoverChain.tla -config rs/moq-net/verify/failover/Mesh.cfg -simulate num=200000 -depth 100
```

| Config | States, time |
| --- | --- |
| `FailoverChain.cfg` | about 7.5M, 3 to 5 minutes |
| `Leave.cfg` | about 8.0M, 3 to 5 minutes |
| `Deaths.cfg` | about 11.6M, 3 to 5 minutes |
| `Standby.cfg` | about 466K, under a minute |
| `Return.cfg` | about 7.4M, 3 to 5 minutes |
| `EndedRead.cfg` | about 10.3M, 7 to 9 minutes |
| `Mesh.cfg` | samples per its `Simulate:` line, about 10 minutes |

A passing `Mesh.cfg` sample is weak evidence: check a change at the middle hop by running it without `-simulate`.

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay on the real stack in `rs/moq-net/tests/integration/failover_chain.rs`: relays are `origin::Producer`s linked over the memory transport (`link`, `priced_link`, a cost to make a route win), a death aborts its sessions, a group read past a failed copy makes `Recover` fetch, and time is simulated. Replay a `Stall` with `rs/moq-net/tests/integration/route_health.rs`, which holds a hop's payload while its sessions stay up. Pin a path the code follows as a `residual_*` test with its own config so the others still pass.

## Coverage

Sync commit: `a943b7156746e28f5990b866debc8f760868811c`, plus the re-armed backfill of a group a draining replaced copy's cache evicts, which needs no step here: no cache evicts a held group (see Not covered). Nor does a finished copy failing a read whose history it could not recover: no fetch is refused, and `EndOk` already waits for `Drained`. Nor does a withdrawn route's copy running to its end (`Route::settling`, `Route::replacing`), for the same reasons and as Not covered says. Nor does a gap declared skipped after a group already read (`Reader::passed_skips`, `place_raised`): groups are consecutive, so none is skipped. Nor does a clean close kept across the copy adopted past it (`Closed`): no copy closes a group short here. Nor does a fetch limited to a group's first frames (`Recover::frame_end`): every fetch here asks for the whole group. Nor does a front moving its datagram readers (`datagram::Front`): they hold no groups, and no track's switch waits on them. Run `git log a943b71567.. -- rs/moq-net/src/model/resume.rs rs/moq-net/src/model/resume rs/moq-net/src/model/front.rs rs/moq-net/src/model/origin.rs rs/moq-net/src/model/origin rs/moq-net/src/model/track.rs rs/moq-net/src/model/track rs/moq-net/src/lite/subscriber.rs rs/moq-net/src/lite/subscriber` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::sync`, `boundary`, `backfill_gaps`; `rs/moq-net/src/model/resume/copy.rs` `Copy::cap`; `rs/moq-net/src/model/resume.rs` `Producer::subscription`; `rs/moq-net/src/model/track/demand.rs` the folded `cap` | `Boundary`, `CapAt`, `StopAt`, `Stopped`, `Unstopped`, `ResumeAsk`, `Demand`, `Moved`, `Switch`, `Subscribe`, `Frame` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::resume_at`, `held_at`, `Resumed`; `rs/moq-net/src/model/track/consumer.rs` `Consumer::lend_head`; `rs/moq-net/src/model/track/producer.rs` the loan taken in `create_group_at` | `Resume`, `Lend`, `HandOut` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::take`, `poll_end`; `rs/moq-net/src/model/track/state/readers.rs` `may_land` and `rs/moq-net/src/model/track/state/lifecycle.rs` (a recovery outliving the track's finish) | `HandOut`, `Drained`, `Askable`, `MayLand`, `EndOk` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::let_go`; `rs/moq-net/src/model/resume/copy.rs` `Copy::retains`; `rs/moq-net/src/model/resume.rs` `Producer::park` | `LetGo`, `Park` |
| `rs/moq-net/src/model/resume/recover.rs` `Recover::wants`, `poll`, `held`, `poll_serving`, `stalls_ended`; `rs/moq-net/src/model/group/consumer.rs` `Consumer::poll_resumed`, `lapsed` | `Recover`, `Holders`, `Exhausted`, `Abort` |
| `rs/moq-net/src/model/resume/recover.rs` `Recover::poll_fetch`; `rs/moq-net/src/model/resume/fetch.rs` `Fetching`; `rs/moq-net/src/model/track/consumer.rs` `fetch_group` | `Ask` |
| `rs/moq-net/src/model/front.rs` `track_ended`, `Action::Finish`; `rs/moq-net/src/model/origin/front.rs` `TrackIo::end` | `FrontFinish`, `Whole` |
| `rs/moq-net/src/model/front.rs` failover and its unroutable end, `Action::Reroute` | `Switch`, `FrontFail` |
| `rs/moq-net/src/lite/subscriber/subscribe.rs` `TrackServe::close_if_ending`; `rs/moq-net/src/lite/subscriber/driver.rs` `SubscriberDriver::abort` | `Shows`, `Withdraw`, `FrontFail` |
| `rs/moq-net/src/model/resume.rs` `Route::answering`, `Phase::Finished` | `Answering`, `LetGo` |
| `rs/moq-net/src/model/front.rs` `Action::Forget`, `Front::track_needs`; `rs/moq-net/src/model/track/producer.rs` `TrackWeak::is_held`, `TrackWeak::poll_held_changed` | `Forget`, `Reads`, `Park` |
| `rs/moq-net/src/model/front.rs` `Front::lagged`, `Front::standby_route`, `Front::watch_for`, `Track::demoted`; `rs/moq-net/src/model/standby.rs` `Standby::poll`, `Evidence::report`, `Evidence::settle`; `rs/moq-net/src/model/track/consumer.rs` `Consumer::debts`; `rs/moq-net/src/model/track/state/groups.rs` `debt`; `rs/moq-net/src/model/track/fill.rs` `FillState::awaits` | `Lag`, `OwedFrom`, `Returns`, `NoReturn` |
| `rs/moq-net/tests/integration/route_health.rs` `Stall` | `Stall`, `Flows`, `Stuck` |

## Not covered

A fetch is never refused, so asking a route again (`Recover::again`) is left to the unit tests in `rs/moq-net/src/model/resume/test.rs`. No source refuses the track, so `Action::Conclude` and `Front::refuse_stranded` are left out (the front's unit tests and `claim_refused_exact_route.rs` cover the latter). No copy closes a group short unprompted (`resume_model.rs` and `resume.model.test.ts` own `Closed`). No cache evicts, so `backfill_gaps` refetching an evicted group (`Copy::drains`) is `verify-resume`'s `Evict.cfg`. Loans happen only at a switch and never run out of cache budget, so the query before a switch (`Action::Query`, `follow_demand`) is the unit test `a_query_resuming_a_new_copy_lends_it_the_head`. Nor does one subscription borrow another's head on the same link (`TrackServe::borrow_head`), which `failures_at_one_instant` in `rs/moq-net/tests/integration/route_audit/failures.rs` sweeps. Compressed groups are left out. No copy's subscription widens after it subscribes, as `follow_demand` in `rs/moq-net/src/model/origin/front.rs` keeps it on its readers' demand, so the standby configs allow at most one early lag and no switch at will: a track that moves back to a route twice can find a relay there that forgot it and subscribed narrower meanwhile, and hang where `follow_demand` would widen it. Only a dead relay's route is withdrawn, so a live withdrawn copy that runs to its end while the front falls back (`TrackIo::withdrawn`) is left to `silent_hangup.rs` and the unit test `a_withdrawn_copy_is_read_until_the_fallback_delivers`. Standbys are checked without Mesh. A read stalled on an ended track moves to another copy only once its group's own expiry fires, which needs a newer group: the track's last group, never superseded, has no budget to outlast. A copy the track left whose idle groups the cache already expired holds nothing to move to, and frame-level (chunked) reads keep their own expiry; neither is modeled.
