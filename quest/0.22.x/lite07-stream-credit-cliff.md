# [M] A moq-lite-07 session past the stream grant fails loud instead of stalling

## Goal

A moq-lite-07 viewer that subscribes to more tracks than its peer's concurrent
bidi stream grant can hold (10,000 by default, `moq_tokio::quic::DEFAULT_MAX_STREAMS`,
which `moq-relay`'s `quic.max_streams` defaults to in `rs/moq-relay/src/config.rs:421`)
no longer waits forever on its extra subscribes. A test covers the session at
the grant's limit and one past it.

Non-goals: changing the lite-07 wire (each subscription keeps its own bidi stream).

## Plan

Found while reviewing `session_high_streams` (PR
https://github.com/moq-dev/moq/pull/11339): with both directions of the mock
transport capped at 10,000 concurrent streams, the 4,000-track fixture runs
normally, but the 10,000-track one never finishes setup (killed after 120 s).
Its viewer needs 10,000 subscription bidi streams beside its own long-lived
bidi Auth Stream (`rs/moq-net/src/lite/session.rs:711`; the Announce Stream is
uni), so it fits only 9,999, and no subscribe returns or errors once the grant
is used up. Set the regression cases at 9,999 and 10,000 subscriptions. The shipped
benches run with unlimited stream credit, so they measure software cost and
cannot show this cliff (module docs in `rs/moq-net/benches/session/mod.rs`).

Reproduce it first with `cluster.join`'s transport limits set to 10,000 in the
`Dense` fixture, then implement the fix and add a regression test under
`rs/moq-net/tests/`.

Decided 2026-12-11 (maintainer, /quest-run): a subscribe past the peer's
concurrent bidi stream limit fails with an error that names stream credit,
and the default limit stays as it is (rejected: raise the default stream
limit; keep the subscribe waiting and report it in stats).

## Waiting

- Maintainer: Which boundary should a fresh lite-07 subscription use? AUTH and each established SUBSCRIBE take one bidi stream each. A new track also needs TRACK until SUBSCRIBE answers (draft sections Transport and Track). At the default grant, the first 9,998 delivered groups but subscriber 9,999 got metadata and no group. Four streams reproduce this on subscriber three.
  - Count setup credit and test 9,998 delivering, then 9,999 and 10,000 refused for stream credit (Recommended) - preserves continuous demand for on-demand tracks and the existing wire
  - Keep 9,999 delivering and design a metadata handoff first - needs a way to learn immutable metadata without a concurrent TRACK for arbitrary on-demand tracks
