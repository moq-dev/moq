---
name: verify-subscribe
description: Model-check lite-07 subscription group accounting and a relay's N-to-1 deduplication across per-range Priority, Group Order, and Max Age (`rs/moq-net/verify/subscribe/`) with TLA+. Use when changing `SUBSCRIBE_DROP`/`SKIP`/`OLD`, the Max Age `SUBSCRIBE_OLD` names, `GROUP_END`, group stream resets, preemption/expiry, per-group priority, demand folding (`demand/ranges.rs`), stale settlement and recovery at a relay, or subscriber tail in `rs/moq-net`.
paths:
  - "rs/moq-net/**"
---

# Verify subscription accounting

`rs/moq-net/verify/subscribe/SubscribeAccounting.tla` checks that one answered lite-07 subscription settles every start (a Group Stream, a GROUP_END, or a drop, skip, or stale verdict), and `SubscribeDedup.tla` checks that a relay folding N readers' ranges into one upstream subscription sends each group once at the right priority and settles no reader on a stale verdict too narrow for it, nor on a drop. Each header states the model and scope; each rule and `.cfg` carries its own comment.

## Run

```sh
quest gate just rs tla moq-net/verify/subscribe/SubscribeAccounting.tla
quest gate just rs tla moq-net/verify/subscribe/SubscribeAccounting.tla -config rs/moq-net/verify/subscribe/SubscribeAccountingCutGroupEnd.cfg
quest gate just rs tla moq-net/verify/subscribe/SubscribeAccounting.tla -config rs/moq-net/verify/subscribe/SubscribeAccountingPlainReset.cfg
quest gate just rs tla moq-net/verify/subscribe/SubscribeDedup.tla -config rs/moq-net/verify/subscribe/SubscribeDedupQuick.cfg
quest gate just rs tla moq-net/verify/subscribe/SubscribeDedup.tla
quest gate just rs tla moq-net/verify/subscribe/SubscribeDedup.tla -config rs/moq-net/verify/subscribe/SubscribeDedupThree.cfg
```

| Config | States, time |
| --- | --- |
| `SubscribeAccounting.cfg` | 163M, 19 minutes |
| `SubscribeAccountingCutGroupEnd.cfg` | a second |
| `SubscribeAccountingPlainReset.cfg` | 93.8M, 11 minutes |
| `SubscribeDedupQuick.cfg` (iterate with this first) | 7.34M, 36 seconds |
| `SubscribeDedup.cfg` | 53.8M, 6 minutes |
| `SubscribeDedupThree.cfg` | 256M, 37 minutes |

Every config passes; none is an open finding.

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay accounting paths in `lite/publisher/serve_group_test.rs` (`lite07_run`, `write_group`, `forward`, `drops`, `SinkSession::with_unacked_fin`) and `lite/subscriber/tests.rs` (`lite07_serving`, `apply_response`, `GroupRecv`). Replay dedup paths at a relay with `tests/integration/widened_max_age.rs`, and the Max Age a drop names with `lite07_end_precedes_blocked_streams_and_reports_expiry` in `lite/publisher/serve_group_test.rs`. In a dedup trace, compare `pubR` with `pubSnap` for what the fold dropped, read `verdict` for each group's decision and named Max Age, and `copy`, `rm`, `how` for what each reader took.

## Coverage

### SubscribeAccounting.tla

Sync commit: `a9c2f028e53a0ee57906f91dac9536114cf00941`. Run `git log a9c2f028e5.. -- rs/moq-net/src/lite/publisher.rs rs/moq-net/src/lite/subscriber.rs rs/moq-net/src/tail.rs rs/moq-net/src/model/track.rs rs/moq-net/src/model/track rs/moq-net/src/model/record.rs rs/moq-net/src/model/group.rs rs/moq-net/src/transport/boxed.rs` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::poll_track` (`Recv::Group`), `serve`, `mark_served`; `rs/moq-net/src/model/record.rs` `Record::told` | `CursorHand` |
| `rs/moq-net/src/model/group.rs` `Producer::finish_at`; `rs/moq-net/src/model/track/state.rs` `appended`, `span_end` | `Finish`, `ends`, `CursorHole` |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::give_way`; `rs/moq-net/src/model/track/subscriber.rs` `Subscriber::give_back`, `Subscriber::hold` | a free cursor verdict (the group returns to the cache untold, held above the record's fold) |
| `rs/moq-net/src/lite/publisher.rs` `poll_forward_drop`, `forward_range`, `drop_range`, `hole`; `rs/moq-net/src/model/record.rs` `Record::report`, `tell`, `untold` | `CursorGiveUp`, `Span` |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::poll_step` (outcomes, `GroupOutcomes::whole`, `GroupOutcomes::cut`) | `PubOutcomes`, `CutSkip` |
| `rs/moq-net/src/lite/publisher.rs` `GroupServe::poll_serve` (`Serve`, `Closed`), `buffer_group_end`, `settle_failed`, `settle_reset`, `accounts`, `poll_given_up`, `GroupContext::reliable_reset`; `rs/moq-net/src/transport/boxed.rs` `Held::reset`, `ListedState::preempted`; `rs/moq-net/src/model/group.rs` `Producer::skip` | `StreamHold`, `StreamFin`, `StreamFail`, `StreamAck`, `SubStop`, `Kept` |
| `rs/moq-net/src/model/record.rs` `Record::fold`, `Record::final_end` | `PubFold` excludes pending starts. `CursorGiveUp` reports a verdict in the same step. Adopting an unreported verdict alone leaves the start pending. |
| `rs/moq-net/src/lite/subscriber.rs` `TrackEntry::open`, `reopen`, `place`; `GroupRecv::poll_serve` (a GROUP_END's span), `UniServe::abort`; `rs/moq-net/src/model/group.rs` `Handle::abort_received` | `SubHeader`, `SubFin`, `SubReset`, `SubStop` |
| `rs/moq-net/src/lite/subscriber.rs` `ServeLoop::apply_response` (`Drop`, `Skip`, `Old`) | `OnDrop`, `OnSkip`, `OnOld`, `SubRecv` |
| `rs/moq-net/src/tail.rs` `Reading::open`, `Reading::account`, `Tail::account`, `Tail::proven` | `acct` |
| `rs/moq-net/src/model/track/producer.rs` `Writer::give_up`, `Writer::skip_received`, `Writer::drop_received`; `rs/moq-net/src/model/track/state.rs` `skip_to` | `rec`, `cached`; a skip at the head no longer replaces a drop, which `CursorGiveUp` still allows, as a `Requests` handle's `skip_groups` does |

TLC broke a rule when the code lacked any of these:

- `Record::told`: serve nothing already told, even when a cursor hands a group out again (`ServedOnce`, `NamedOnce`).
- `forward_range`, `settle_failed`: a drop of a group held whole names its span (`QuietIsSettled`).
- `GroupOutcomes::whole`: a buffered GROUP_END records its span's starts as told (`NamedOnce`).
- Starts inside a span whose stream dropped before the group finished whole are skipped where untold (`QuietIsSettled`).
- `GroupOutcomes::cut`: a reset or stop after a GROUP_END that still accounts for the group skips its starts again, since it may cut the GROUP_END (`QuietIsSettled`, `SubscribeAccountingCutGroupEnd.cfg`); `NamedOnce` exempts those starts.
- `accounts`: a reset before the transport took the header is named in a drop (`QuietIsSettled`).
- `GroupContext::reliable_reset`: without RESET_STREAM_AT, or over WebTransport, every reset group is named (`QuietIsSettled`, `SubscribeAccountingPlainReset.cfg`).
- `skip_received`: a skip supersedes a copy that did not finish the group whole (`SkipSupersedes`).

### SubscribeDedup.tla

Sync commit: `6287d5a4e501103ea420583381a78dd3e3da0389`. Run `git log 6287d5a4e5.. -- rs/moq-net/src/model/track/demand rs/moq-net/src/model/track/demand.rs rs/moq-net/src/lite/subscribe.rs rs/moq-net/src/lite/publisher.rs rs/moq-net/src/lite/subscriber.rs rs/moq-net/src/lite/subscriber/fills.rs rs/moq-net/src/model/subscription.rs rs/moq-net/src/model/subscription/window.rs rs/moq-net/src/model/group.rs` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/model/track/demand/ranges.rs` `Ranges::union`, `Ranges::fold`; `rs/moq-net/src/model/track/demand.rs` `Subscriptions::combined` | `Folds`, `Fold`, `Update`, `FoldRule` |
| `rs/moq-net/src/lite/publisher.rs` `Steer::serving`, `poll_policy`, `GroupServe::poll_steer`; `rs/moq-net/src/model/subscription.rs` `Policy::top`, `Policy::covers` | `PubPrio`, `PubOrder`, `TopPrio`, `TopOrder` |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::poll_track` (`Recv::Group`), `TrackRun::serve`, `TrackRun::mark_served` | `Send`, `told` |
| `rs/moq-net/src/model/subscription/window.rs` `Budget::at`; `rs/moq-net/src/model/track/expiry.rs` `GroupExpiry::is_expired`; `rs/moq-net/src/model/group.rs` `Consumer::expired_under`; `rs/moq-net/src/lite/publisher.rs` `GroupServe::settle_failed` | `Wanting`, `Widest`, `PubJudged`, `Judge` |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::hole`; `rs/moq-net/src/model/subscription.rs` `Subscription::narrowest`; `rs/moq-net/src/lite/subscribe.rs` `SubscribeResponse::given_up` | `GiveUp`, `Narrowest`, `PubUnjudged`, `GivenUp`, `verdict` |
| `rs/moq-net/src/lite/publisher.rs` `TrackRun::hold_hole`, `buffer_hole`, `release_held` (`held_narrowest`) | `PubStart`, `hn` |
| `rs/moq-net/src/lite/subscriber.rs` `ServeLoop::apply_response` (`Old`, `Drop`) | `Arrive`, `rm` |
| `rs/moq-net/src/model/track/expiry.rs` `settles`, `Drift::settles` | `Take` |
| `rs/moq-net/src/lite/subscriber/fills.rs` `RangeFills`, `Recovery::new` | `Serve` (`recov`), `RecoverAnswer` |

TLC broke a rule when the code lacked any of these:

- `Record::told`: serve a group once however many upstream ranges cover it (`SentOnce`).
- `apply_response`: record a stale verdict under the Max Age the wire names, never the relay's own or widest reader's budget (`NoPoison`).
- `held_narrowest`: a group given up before the first SUBSCRIBE_START names no wider Max Age than the narrowest asked when it was given up (`ShedNoWider`).
- `Recovery`: a reader wider than a stale record, or owed a dropped group, gets the group on the relay's own request (`QuietIsSettled`).
- Priority comes only from ranges that have not expired the group (`EffectivePolicy`).
- A group is OLD only once every covering range expired it (`JudgedWidest`).
- Fold a range only at a priority and order that decide every group it wants the same; folding everything into a held `Range::ALL` breaks `FoldRule`.

## Not covered

SubscribeAccounting.tla also leaves out probe ranges (`Kind::Probe`), relay head fetches (`fetches_from`, a free choice here), `shed_edge` (stood in by `Evict`), the ledger's `MAX_RUNS` cap, drop-set trimming and idle expiry, the separate `Misses::given_up` storage, `Steer` and preempt choice, SUBSCRIBE_END (`drop_unserved`), the Subscribe Stream's FIN and cancellation, session close, versions before lite-07, relays forwarding drops, datagrams, copy readers (`poll_drop`), FETCH, `FrameIngest::try_drain_end`, `Open::Duplicate`, and lite-05/06 keying (`Rekey`).

SubscribeDedup.tla also leaves out time starts, lags, placed joins (and with them the groups in flight a placement re-ranks, which SendCredit.tla's `Age` covers), probes, retunes, readers judging staleness on their own clock, `settles`' extra conditions, `max_age_bound`, fills riding the subscription (`FillAsk::merge`), relay chains, the Subscribe Stream's FIN, and readers rejoining: each reader joins at most once, so a recovery's refusal never clears for it as `forget_answered` clears it for a later request.
