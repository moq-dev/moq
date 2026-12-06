---
name: verify-reconnect
description: Model-check client reconnect and GOAWAY handovers (`rs/moq-net/src/reconnect.rs`, `moq_tokio::Connection`) with TLA+. Use when changing connect policy, per-dial tokens (`Dials`), predecessor drain/retirement, fallback probes, or redirect redials.
---

# Verify reconnect and GOAWAY handovers

`rs/moq-net/verify/reconnect/Handover.tla` checks that `Reconnect`, as `Connection::run` drives it, never reports a stale, refused, or orphaned session, fails fast until a session is established, and follows redirects, across every ordering of GOAWAYs, closes, and deadlines. Its header states the model and scope; each rule, the `VIEW`, and each `.cfg` carries its own comment.

## Run

```sh
quest gate just rs tla moq-net/verify/reconnect/Handover.tla
quest gate just rs tla moq-net/verify/reconnect/Handover.tla -config rs/moq-net/verify/reconnect/RestartHandoff.cfg
quest gate just rs tla moq-net/verify/reconnect/Handover.tla -config rs/moq-net/verify/reconnect/Dials.cfg
quest gate just rs tla moq-net/verify/reconnect/Handover.tla -config rs/moq-net/verify/reconnect/Calls.cfg
```

| Config | States, time |
| --- | --- |
| `Handover.cfg` (default) | about 71M, about 12 minutes |
| `RestartHandoff.cfg` | about 11M, about 2 minutes |
| `Dials.cfg` | about 11M, about 2 minutes |
| `Calls.cfg` | about 19M, about 3 minutes |

All pass at the sync commit.

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay on the policy with the helpers in `reconnect/tests.rs` (`next`, `handshake`, `on_fallback`, `probe`, `connected`, `failed`, `probed`, a server's `goaway(..)`), one call per step, on the simulated clock. A path through `Shared` needs `moq-tokio`'s connection tests instead.

## Coverage

Sync commit: `686f74241399b7ca9d13471a8e973c918915ae81`. Run `git log 686f742413.. -- rs/moq-net/src/reconnect.rs rs/moq-net/src/reconnect/ rs/moq-tokio/src/connection.rs` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/reconnect.rs` `Reconnect::poll` (queue, predecessor, phases), `follow` | `Pop`, `Retire`, `IdleClose`, `FollowPred`, `Dial`, `Abandon`, `BackoffEnds`, `Establish`, `LiveEnds`, `LiveTimesOut`, `ProbeAsk`, `ProbeAbandon` |
| `rs/moq-net/src/reconnect.rs` `established`, set in `poll` by a GOAWAY, the session's acceptance, or on a silent version the healthy bar, and `walk_failed` and `closed` failing fast until it is set | `established`, the session's `accepted`, the session's `silent` (`Session::is_silent`), `Healthy`, `Ages`, `EndGoaway`, `LiveEnds`, `Failed`, `Abandon`, `EndClosed` |
| `rs/moq-net/src/reconnect.rs` `connected`, `fallback`, `failed`, `probed` | `Connected`, `Failed`, `ProbeFails`, `ProbeGetsThrough` |
| `rs/moq-net/src/reconnect.rs` `end`, `closed`, `done`, `Predecessor` | `EndGoaway`, `EndClosed`, `Done`, `Retire`, `IdleClose` |
| `rs/moq-net/src/reconnect.rs` `dial`, `signed`, `probe`, `probe_signed`, `poll_answer`, and `walk_failed` and `closed` failing fast with dials until established | `Dial`, `Signed`, `SignRefused`, `SignExpires`, `ProbeAsk`, `ProbeSigned`, `Retries` with `Dials = TRUE` (`Dials.cfg`) |
| `rs/moq-net/src/reconnect.rs` `handover`, `hand_over`, `leave`, `Predecessor::replaced`, `Predecessor::poll_idle` (gated on the successor's synced announcements) | `HandoverCall`, `HandOver`, `Leave`, `Cap`, `IdleClose`, `requested`, `capped`, the session's `synced`, `NoCutPredecessor` with `Calls = TRUE` (`Calls.cfg`) |
| `rs/moq-net/src/reconnect.rs` `Restart::Handoff` | `LiveEnds` and `WaitOut` with `Restart = "handoff"` (`RestartHandoff.cfg`) |
| `rs/moq-net/src/reconnect/redirect.rs` `Redirect::target` | `Refused` and `Endpoints` |
| `rs/moq-tokio/src/connection.rs` `run`, `Shared::connected`, `migrating`, `retired`, `offline`, `end`; `Connection::stop`, which `close` and `drain` take the live session and predecessor through | `Connected`, `Apply`, `OnEstablished`, `OnMigrating`, `OnRetired`, `OnOffline`, `OnDone`, `spred` |

## Not covered

Beyond the header's scope: `ATTEMPT`, `Verdict::Settled` and `Unusable`, `Failure::Exhausted`, `Dial::failure`, fixed targets, `Monitor`, bandwidth forwarding, and the QUIC fresh-port retry; a session's healthiness is chosen freely, which covers a redirect loop. The tests in `reconnect/tests.rs` and `moq-tokio`'s connection and drain tests own the timing and `close_by`.
