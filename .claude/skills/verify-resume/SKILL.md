---
name: verify-resume
description: Model-check logical track resume across route switches (`rs/moq-net/src/model/resume.rs`) with TLA+. Use when changing switch boundaries, copy capping, backfill, copy retention, or track-end ordering.
paths:
  - "rs/moq-net/**"
---

# Verify track resume

`rs/moq-net/verify/resume/ResumeReader.tla` checks that one reader of a logical track served across route switches gets each group once, ends cleanly only when complete, and leaks no copies. Its header states the model and scope; each rule and `.cfg` carries its own comment. Whether a copy's too-old (`OLD`) verdict may end a read is checked in Rust: see [stale-copy recovery](../../../rs/moq-net/verify/README.md#stale-copy-recovery).

## Run

```sh
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/ThreeRoutes.cfg
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/Evict.cfg
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/Skip.cfg
quest gate just rs tla moq-net/verify/resume/ResumeReader.tla -config rs/moq-net/verify/resume/SkipThree.cfg -simulate num=200000 -depth 100
```

| Config | States, time |
| --- | --- |
| `ResumeReader.cfg` | 20.1M, 8 minutes |
| `ThreeRoutes.cfg` | 5.0M, 1.5 minutes |
| `Evict.cfg` | 14.4M, 4 minutes |
| `Skip.cfg` | 2.6M, under 1.5 minutes |
| `SkipThree.cfg` | too large to exhaust (past 180M unfinished); 200k simulated behaviors, 3 minutes |

No open findings. Mutations that must fail: `Evict.cfg` with `ReArm = FALSE` fails `CleanEndIsComplete`; dropping the cross-copy skip union from `Retains`' wait fails `QuietIsSettled`. A mutant that ignores the cap in `Copy::skipped_in` passes both skip configs, so check that clip by reading.

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay as a test in `model/resume/test.rs`, one call per step: `received_copy` (route), `routes.serve(copy.consume())` (switch), `write` (landing group), `finish()` (declared end), `abort(..)` (route failing), `drain` or `poll_recv_group` (poll). Pin a path the code follows as a `residual_*` test with its own config marked `\* Open finding:`.

## Coverage

Sync commit: `bdda60ac0cf0442dc0bea01e6a315b034165a841`, plus a finished track's serving copy that fails owing history failing its read. Run `git log bdda60ac0cf0442dc0bea01e6a315b034165a841.. -- rs/moq-net/src/model/resume.rs rs/moq-net/src/model/resume rs/moq-net/src/model/skips.rs rs/moq-net/src/model/track.rs rs/moq-net/src/model/track rs/moq-net/src/lite/subscriber.rs rs/moq-net/src/lite/subscriber` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::sync`, `boundary`; `rs/moq-net/src/model/resume/copy.rs` `Copy::cap` (copy reuse, new copy at the boundary, replaced copies capped) | `Sync`, `Boundary`, `Cap`, `Serve` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::backfill`, `backfill_gaps`, `rescan_drains`; `rs/moq-net/src/model/resume/copy.rs` `Copy::drains`, `Copy::may_drain` | `Backfill`, `BackfillGaps`, `Rescan`, `DrainsBy` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::poll_first`, `deliverable`, `take`; `rs/moq-net/src/model/resume/copy.rs` `Copy::done` | `Poll`, `Pass`, `Scan`, `Peek`, `Deliverable`, `Take` |
| `rs/moq-net/src/model/track/cursor.rs` `Cursor::poll_recv_with`, `Cursor::pick_arrival` (Group Order pick) | `Peek` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::let_go`; `rs/moq-net/src/model/resume/copy.rs` `Copy::retains` | `LetGo`, `Retains` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::poll_end` | `PollEnd` |
| `rs/moq-net/src/model/resume.rs` `Producer::splice`, `serve_from`, `Producer::end`, `Phase::Finished` | `Serve`, `FrontFinish`, `FrontFail` |
| `rs/moq-net/src/model/track/state/lifecycle.rs` `is_complete`; `rs/moq-net/src/model/track/state/readers.rs` `may_land`; `rs/moq-net/src/model/track.rs` `max_key`; `rs/moq-net/src/model/track/consumer.rs` `Consumer::latest_key`, `Consumer::poll_arrived`; `rs/moq-net/src/model/track/subscriber.rs` `track::Subscriber::has_unread_group`; `rs/moq-net/src/model/track/producer.rs` `Producer::finish_shared` | `Seal`, `Held`, `MayLand`, `Latest`, `Landed`, `HasUnread`, `Settle` |
| `rs/moq-net/src/model/track/state/shedding.rs` `evict_group` | `Evict`, `Arrived` |
| `rs/moq-net/src/model/resume/reader.rs` `Reader::skipped_in`, `settle_spans`; `rs/moq-net/src/model/resume/copy.rs` `Copy::skipped_in`; `rs/moq-net/src/model/skips.rs` `Skips::learn` (via `Harvest::release` on switch and release, excluding drop polls) | `Known`, `kept` in `Serve`, `Sync` and `LetGo` |
| `rs/moq-net/src/model/track/state/drops.rs` `skip_groups` | `Skip` |

## Not covered

ResumeReader has one reader, so cursor sharing across readers, different resume floors, pool-pressure shedding, and copies kept for later readers (`Producer::serve_from`, `park`, `unpark`, `release`, a dropped reader of a copy the front no longer serves) are left out, as are `Reader::skipped`, skip drop variants, a skipped last group, compressed groups, fetches, ordered or ascending reads, refusals, drops and their reports, and re-offers. `Pick::Ranked` and `Subscriber::give_back` belong to SendCredit.tla. `resume_model.rs`'s proptest and the tests in `model/resume/test.rs` own the rest.
