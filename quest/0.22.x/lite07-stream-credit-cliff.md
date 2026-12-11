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
`Dense` fixture, then implement the chosen fix and add a regression test under
`rs/moq-net/tests/`.

## Waiting

- Maintainer: What should a lite-07 subscribe do once the peer's concurrent bidi stream grant is used up?
  - Fail loud past the grant (Recommended) - the subscribe returns an error that names stream credit (and stats count it), so a 10,000-track consumer sees why instead of hanging; the default grant stays as it is
  - Raise the default grant to cover `session::Limits` scale - keeps large consumers working, but every connection's peer may then hold that many streams' state
  - Keep waiting, but report it - a subscribe stays queued until credit returns, with a stats gauge of subscribes waiting on credit
