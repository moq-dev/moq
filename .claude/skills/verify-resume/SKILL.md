---
name: verify-resume
description: Model-check logical track resume across route switches (`rs/moq-net/src/model/resume.rs`) with TLA+. Use when changing switch boundaries, copy capping, backfill, copy retention, or track-end ordering.
paths:
  - "rs/moq-net/**"
---

# Verify track resume

`rs/moq-net/verify/resume/ResumeReader.tla` checks that one reader of a logical track served across route switches gets each group once, ends cleanly only when complete, and leaks no copies. `rs/moq-net/verify/recover/StaleRecover.tla` checks that a copy's too-old (`OLD`) verdict ends a read only when the reader's own request would get the same answer upstream. Their headers state the model and scope; each rule and `.cfg` carries its own comment.

## Run

```sh
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/ThreeRoutes.cfg
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/Evict.cfg
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/Skip.cfg
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/SkipThree.cfg -simulate num=200000 -depth 100
quest gate just rs tla moq-net/verify/recover/StaleRecover.tla
```

| Config | States, time |
| --- | --- |
| `ResumeReader.cfg` | 20.1M, 8 minutes |
| `ThreeRoutes.cfg` | 5.0M, 1.5 minutes |
| `Evict.cfg` | 14.4M, 4 minutes |
| `Skip.cfg` | 2.6M, under 1.5 minutes |
| `SkipThree.cfg` | too large to exhaust (past 180M unfinished); 200k simulated behaviors, 3 minutes |
| `StaleRecover.cfg` | under a second |

No open findings. Mutations that must fail: `Evict.cfg` with `ReArm = FALSE` fails `CleanEndIsComplete`; dropping the cross-copy skip union from `Retains`' wait fails `QuietIsSettled`; StaleRecover with `Rule = "stand"` or `Recorded = "current"` fails `AnswersAsUpstream`, and `Rule = "ask"` fails `AsksOnlyWhenWider`. A mutant that ignores the cap in `Copy::skipped_in` passes both skip configs, so check that clip by reading.

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay as a test in `model/resume/test.rs`, one call per step: `received_copy` (route), `routes.serve(copy.consume())` (switch), `write` (landing group), `finish()` (declared end), `abort(..)` (route failing), `drain` or `poll_recv_group` (poll). Pin a path the code follows as a `residual_*` test with its own config marked `\* Open finding:`.

## Coverage

Sync commit: `8d3c0ab00669a57d359b00da7b47d7dbb53632c1`, for ResumeReader and StaleRecover alike. Run `git log 8d3c0ab006.. -- rs/moq-net/src/model/resume.rs rs/moq-net/src/model/skips.rs rs/moq-net/src/model/track.rs rs/moq-net/src/lite/subscriber.rs` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/model/resume.rs` `Reader::sync`, `boundary`, `Copy::cap` (copy reuse, new copy at the boundary, replaced copies capped) | `Sync`, `Boundary`, `Cap`, `Serve` |
| `rs/moq-net/src/model/resume.rs` `Reader::backfill`, `backfill_gaps`, `rescan_drains`, `Copy::drains`, `Copy::may_drain` | `Backfill`, `BackfillGaps`, `Rescan`, `DrainsBy` |
| `rs/moq-net/src/model/resume.rs` `Reader::poll_first`, `deliverable`, `take`, `Copy::done` | `Poll`, `Pass`, `Scan`, `Peek`, `Deliverable`, `Take` |
| `rs/moq-net/src/model/track.rs` `Cursor::poll_recv_with` (Group Order pick) | `Peek` |
| `rs/moq-net/src/model/resume.rs` `Reader::let_go`, `Copy::retains` | `LetGo`, `Retains` |
| `rs/moq-net/src/model/resume.rs` `Reader::poll_end` | `PollEnd` |
| `rs/moq-net/src/model/resume.rs` `Producer::splice`, `serve_from`, `Producer::end`, `Phase::Finished` | `Serve`, `FrontFinish`, `FrontFail` |
| `rs/moq-net/src/model/track.rs` `TrackState::is_complete`, `may_land`, `max_key`, `Consumer::latest_key`, `Consumer::poll_arrived`, `track::Subscriber::has_unread_group`, `Producer::finish_shared` | `Seal`, `Held`, `MayLand`, `Latest`, `Landed`, `HasUnread`, `Settle` |
| `rs/moq-net/src/model/track.rs` `TrackState::evict_group` | `Evict`, `Arrived` |
| `rs/moq-net/src/model/resume.rs` `Reader::skipped_in`, `Copy::skipped_in`, `rs/moq-net/src/model/skips.rs` `Skips::learn` (from `Reader::sync` and `let_go`; `Reader::keep_floor_skips` is left out) | `Known`, `kept` in `Sync` and `LetGo` |
| `rs/moq-net/src/model/track.rs` `TrackState::skip_groups` | `Skip` |
| `rs/moq-net/src/model/resume.rs` `Recover::undelivered`, `outgrows_judging`, `poll_serving` (StaleRecover) | `Recover` |
| `rs/moq-net/src/model/track.rs` `Producer::judge_under`, `Consumer::judged_under`, `settles` (StaleRecover) | `Retune`, `Reset`, `Recover` |
| `rs/moq-net/src/lite/subscriber.rs` `narrowest` (StaleRecover) | `Reset` (`Recorded`) |

## Not covered

ResumeReader has one reader, so the shared logical-track `Skips`, its pool-pressure shedding, and copies kept for later readers (`Producer::serve_from`, `park`, `unpark`, `release`, a dropped reader of a copy the front no longer serves) are left out, as are `Reader::skipped`, skip drop variants, a skipped last group, compressed groups, fetches, ordered or ascending reads, refusals, drops and their reports, and re-offers. `Pick::Ranked` and `Subscriber::give_back` belong to SendCredit.tla. StaleRecover leaves out caps, route changes, and resets that give up a delivery rather than judge an age (evicted, too far behind, delivery timeout). `resume_model.rs`'s proptest and the tests in `model/resume/test.rs` own the rest.
