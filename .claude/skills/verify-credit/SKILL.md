---
name: verify-credit
description: Model-check receive and send stream credit, pacing, paused budgets, and stuck-window eviction (`rs/moq-net/verify/credit/`) with TLA+. Use when changing flow-control, pacing, or credit-accounting code in `rs/kuic` or `rs/moq-net`.
paths:
  - "rs/kuic/**"
  - "rs/moq-net/**"
---

# Verify credit

`rs/moq-net/verify/credit/ReceiveCredit.tla` checks one connection's receive credit (kuic leases and stuck-window eviction, moq-net ingest pacing and the paused budget) never leaks, overflows the window, or hangs; `SendCredit.tla` checks the sender's wait for stream credit never stalls a subscription or holds back a higher-ranked group. Each header states the model and scope; each rule, witness, and `.cfg` carries its own comment.

- `Progress` and `Ends` check liveness through safety (TLC's liveness check is far slower); `Guarded` confirms `Ends` reads the step guards right. Check a witness (`Never*`, expected to fail) after changing a step's guard.
- The allowance rules hold only because the hand back sets the shaped window (`Lease::set_window`) under the same lock before queueing the grant; set in a later lock hold, a driver thread could grant from the old window, and granted credit cannot be taken back.
- `ReceiveCreditReopen.cfg` checks `ChargedAllowance` and `WithinAllowanceFits`. In this fixed-frame model only excess credit can prevent a pause. With varying frame sizes an ordinary gate can close early, so the slot limit applies only after the writer has bypassed pacing.

## Run

```sh
quest gate bash sh/tla.sh rs/moq-net/verify/credit
quest gate just rs tla moq-net/verify/credit/ReceiveCredit.tla -config rs/moq-net/verify/credit/ReceiveCreditSegments.cfg
```

| Config | States, time |
| --- | --- |
| `ReceiveCredit.cfg` | 404k, 3 s |
| `ReceiveCreditMixed.cfg` | 633k, 11 s |
| `ReceiveCreditSegments.cfg` | 517k, 10 s |
| `ReceiveCreditWide.cfg` | 143k, 3 s |
| `ReceiveCreditThree.cfg` | 1.62M, 30 s |
| `ReceiveCreditReopen.cfg` | 1.15M, 12 s |
| `ReceiveCreditGuards.cfg` | 12.1k, 4 min |
| `ReceiveCreditMixedGuards.cfg` | 1.1k, 2 s |
| `SendCredit.cfg` | 88.3k, 5 s |
| `SendCreditPriority.cfg` | 102k, 4 min |
| `SendCreditStreams.cfg` | 331k, 17 s |
| `SendCreditLive.cfg` | 44.9k, 2 s |
| `SendCreditMixed.cfg` | 5.9k, 9 s |

Every config passes.

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay on the code:

- kuic: the stuck-window tests in `connection/streams/state.rs` (`stuck`, `lease_out_holds_eviction_off`, `evicted_taken_bytes_keep_credit_until_stop`); orderings against the packet builder in `tests/sim.rs`.
- ingest: `Credited` in `coding/reader/tests.rs`.
- send: the `Opener` tests in `transport/open/tests.rs` and `TrackRun`'s tests in `lite/publisher/serve_group_test.rs`.

In a receive trace, follow `pc`, `q[s]`'s `arr`, `taken`, `rel`, and `msd`, `charge`, and `slot` per stream.

## Coverage

Sync commit: `a584b6176bdef5733558df3571958f64585d200f`. Run `git log a584b6176b.. -- rs/moq-quic/src/connection/streams rs/kuic/src/connection/streams rs/moq-net/src/coding/reader.rs rs/moq-net/src/transport/boxed.rs rs/moq-net/src/transport/open.rs rs/moq-net/src/model/pace.rs rs/moq-net/src/model/frame.rs rs/moq-net/src/model/group.rs rs/moq-net/src/model/track/admits.rs rs/moq-net/src/lite/publisher.rs` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/kuic/src/connection/streams/state.rs` `StreamsState::received` | `Send` |
| `rs/kuic/src/connection/streams/state.rs` `StreamsState::write_control_frames`; `rs/kuic/src/connection/streams/recv.rs` `Recv::max_stream_data`, `Recv::can_send_flow_control`, `Recv::sent_max_stream_data`, `Recv::set_window`, `Recv::credit` | `Transmit`, `Limit`, `CanGrant`, `Credit` |
| `rs/kuic/src/connection/streams/lease.rs` `poll_lease`, `restore`, `release`, `queue_max_stream_data`, `Leased::release`, `Lease::set_window` | `Lease`, `HandBack`, `Queue`, `Shape` |
| `rs/kuic/src/connection/streams/lease.rs` `evict_if_stuck`, `trim_unlooked`; `rs/kuic/src/connection/streams/state.rs` `StreamsState::ranks`, `StreamsState::unlooked`, `StreamsState::stuck_waiting`, `StreamsState::evicted_held` | `Pass`, `EvictLoop`, `Evict`, `Unlooked`, `Order`, `stuckWaiting` |
| `rs/kuic/src/connection/streams/state.rs` `StreamsState::stream_recv_freed`, `StreamsState::set_receive_window`, `StreamsState::add_read_credits` | `HandBack`, `ShrinkWindow`, `MaxData` |
| `rs/moq-net/src/coding/reader.rs` `Reader::poll_read_frame`, `Reader::poll_admit`, `Reader::poll_pace` | `Step`, `Park`, `Write` |
| `rs/moq-net/src/model/frame.rs` `Producer::poll_ready`, `Producer::unsealed`, `Producer::room`, `Producer::unsealed_after`; `rs/moq-net/src/model/pace.rs` `window`, `Pace::paced`, `Pace::ahead`, `Pace::took`, `Pace::park`, `Pace::room` | `Paced`, `Unsealed`, `PaceWindow`, `Take`, `Room` |
| `rs/moq-net/src/model/group.rs` `Producer::poll_paced`, `Producer::was_unpaced`, `Producer::room`, `Handle::poll_unowed`, `Handle::owed`, `Handle::hold`, `Handle::held` | `Paced`, `Room`, `Arrive`, `Drop` |
| `rs/moq-net/src/model/track/admits.rs` `Admits::admits`, `Admits::poll_passed`, `Counted`, `StandIn`; `rs/moq-net/src/model/track/cursor.rs` `Cursor::count_admitted`; `rs/moq-net/src/model/track/consumer.rs` `Subscribing::reading`, `Subscribing::stand_in`; `rs/moq-net/src/model/resume/copy.rs` `Copy::reading`; `rs/moq-net/src/model/resume.rs` `Producer::subscribe` | `Arrive`, `PassOver`, `Again` |
| `rs/moq-net/src/transport/boxed.rs` `Budgeted::window`, `Budgeted::pause`, `Budgeted::held`, `Budgeted::release`, `Shared::reserve`, `Pacing::cap`, `Pacing::allowance`, `Slots::take`, `Budgeted::shape`, `Budgeted::shaper`, `Shaper::window` | `PaceWindow`, `Charge`, `charge`, `Stop`, `Cap`, `Allowance`, `LowestFree`, `Shape` |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::opening`, `TrackRun::gave_way`, `GroupServe::poll_open`, `TrackRun::stuck`, `TrackRun::give_way`, `GroupServe::give_way`, `TrackRun::rerank`, `GroupServe::poll_rank`, `TrackRun::poll_step`, `TrackRun::poll_track`, `TrackRun::recover`, `poll_policy` | `PollOpen`, `Stuck`, `Admitted`, `Outranking`, `Cursor`, `InGroup`, `Age`, `Step` |
| `rs/moq-net/src/model/track/subscriber.rs` `Subscriber::poll_recv_group_above`, `Subscriber::give_back`; `rs/moq-net/src/model/track/cursor.rs` `Cursor::give_back`, `Cursor::best_unread`, `Cursor::first_unread`; `rs/moq-net/src/model/resume/reader.rs` `Reader::poll_first`; `rs/moq-net/src/model/resume/subscriber.rs` `Subscriber::give_back` | `Best`, `Outranking`, `Admitted`, `Cursor` |
| `rs/moq-net/src/transport/open.rs` `Rank::preempts`, `Line::join`, `Line::leave`, `Line::wake_head`, `Line::resets`, `Lines::make_room`; `rs/moq-net/src/priority.rs` `in_group` | `Rank`, `Above`, `Join`, `Leave`, `Preempts`, `MakeRoom`, `InGroup` |

What the model assumes of that code:

- A stopped stream returns its paused credit and frees its slot (`Stop`).
- A group not yet picked up is owed only while some cursor admits it; every move of a cursor's window, floor, or cap, or its leaving, recounts (`Cursor::count_admitted`, `Counted`); a key-order cursor admits nothing below where it reads next. A reader on a relayed copy counts every group within its local bounds until its cursor exists (`Subscribing::reading`), and a relay front's demand subscription stands in for its readers while none counts there (`Subscribing::stand_in`).
- An evicted reader's taken units keep their credit until it stops (`evicted_held`).
- Without `give_way`, or the cursor handing out an outranking group while `stuck`, `SendCreditLive.cfg` breaks `TopDelivered`; configs without a live group miss it.
- `Cursor::best_unread` takes the best of each range's first wanted group, relying on each range ranking its run in its own order and an older group never being fresher; the model takes the best of all at once (`Best`).
- Admission must come after the ranked read: otherwise `SendCreditMixed.cfg` breaks `NoHeadOfLine` and `Ends`.
- A live join placed past a group takes it and every older group out of the join's coverage, as `Age` does one at a time: `TrackRun::poll_track` rechecks the placement (`Window::revision`) on each wake of the track side and re-ranks the groups in flight and the one waiting (`TrackRun::recover`). A frame that proves a measured join, in a group already in flight, wakes only that group's stream, so its placement waits for the next wake of the track side ([quest](/quest/0.22.x/frame-placed-join-rank.md)).

## Not covered

Beyond the headers' scope: rate caps, a want past a shrunk window (`TooLarge`), frame header bytes, peer resets on receive, relay chains (pausing is per hop), the front's shedding past a pause, group expiry and a cursor that admits a group but never reads, retunes, and transports without shaping (`Shaping::Unsupported` in `Budgeted`, no eviction to model). A reader that restores a lease and parks elsewhere is left out: `restore()` reruns eviction only if an earlier pass waited on that lease, so such a reader must release or stop. TLC's simulate mode crashes on ReceiveCredit.tla, so run larger shapes exhaustively.
