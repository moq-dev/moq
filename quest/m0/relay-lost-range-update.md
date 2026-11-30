# [L] A range update a relay forwards upstream always reaches the upstream relay

## Goal

A reader of a time-keyed track behind two relays reads the track in order every run. That
holds when a `Live` reader warmed the downstream relay's copy at key `K` first, and the second
reader subscribes from the oldest group, ascending. The second reader gets `SubscribeStart` at
0, group `K`, and `SubscribeDrop 0..K`, and its ordered read moves past key 0. It holds under
any scheduling delay. The upstream relay decodes the downstream relay's subscription updates
in order, and no demand a reader is still owed is lost on the way. Coalescing stays: a pending
edit may still fold into a later one, as long as the folded result keeps every range still
wanted.

Non-goals: a downstream app's workaround, and cache parity between a warmed copy and a cold one
([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) owns that).

## Plan

Decided 2026-11-30 (maintainer, /quest-run): ✅ m0, blocks the 0.22.0 cut (rejected: m3 after the cut; leave it to the m4 quest update)

Evidence:
[moq-dev/moq#9961 (comment)](https://github.com/moq-dev/moq/pull/9961#issuecomment-7291663550).
A downstream load test hung 24 of 192 runs at `1518f576f7`, and still 30 of 192 with #9961
merged in. Every traced failure had the same signature. In passing runs, the drop arrives
about 10 ms after the start. One run was traced with
`RUST_LOG=moq_net=trace,moq_relay=debug`. The downstream relay served `K` from its copy and
forwarded a `0..K` range update upstream. The upstream relay never decoded that update, and
answered a different update on the same subscription instead. Only one run was followed, so
the exact line is unconfirmed. Any ordered oldest-first read through a warmed relay can hang
this way, and the 0.22.0 cut must not ship with it. The culprit PR is unknown; find it with
blame once the cause is found, and name it under the PR's `## Caused by`.

1. **Reproduce deterministically.** Write a two-relay `rs/moq-net` integration test, beside
   `rs/moq-net/tests/integration/time_keyed_start.rs`. Use the `peer`/`peer_with_latency`
   harness on a paused or manual `kio` clock, with a `moq-lite-07-wip` session. Make it hang
   every run by delaying only the code under test. For example, hold the downstream relay's
   SUBSCRIBE_UPDATE write, the publisher's stream credit, or the hop's stream data until a
   second demand change lands, or delay the upstream relay's read of the subscribe stream.
   Never load the host: no busy loops, no parallel copies, no `stress`. If a seam is missing,
   add the smallest test-only hook to the mock transport (`tests/integration/support/`), not
   to production code. The repro counts when the oldest-first reader stalls at key 0. Then
   find where the `0..K` edit goes missing, on the same Subscribe Stream: whether the
   downstream relay's write completes (an `encoding` trace fires before then, and a failed
   flush discards buffered bytes), and whether the upstream relay decodes it and applies it.
2. **Fix the root cause.** Don't retry, re-send on a timer, or add a timeout. Places to look
   first, none confirmed:
   - `rs/moq-net/src/lite/subscriber.rs`: `SubStream::edit` advances `live` before
     `buffer_update` writes the edit. A change that arrives while an update is flushing sets
     `deferred` and drops its `pref`, then re-reads `serving.subscription()` once the flush
     completes, and `begin` clears `deferred` whenever it leaves `Sub::None`. And a `poll_flush`
     error drops the buffered update as "subscribe update dropped", while `live` already holds
     its ranges. Any of these can let the next edit restate ranges the publisher never got,
     which matches "a different update on the same subscription".
   - `rs/moq-net/src/lite/publisher.rs`: `RequestServe::poll_requester`, `apply`, and
     `then` fold updates that arrive before the reply starts serving. Check that nothing
     stops reading the requester while a reply is pending or finishing.
   - The Range ID bookkeeping: `lite::LiveRanges::apply` on the publisher must mirror the
     subscriber's `edit_keyed` edit for edit.

   Follow `REVIEW.md` -> State. If the cause is the subscriber's record of which ranges are
   live upstream running ahead of the wire, that record changes only once the update that
   carries them is on the wire, kept in one state under one lock, not in a flag beside it. If
   the cause is on the publisher side, fix it there and leave the subscriber alone. Keep the AGENTS.md cache rule: a reader's delivery never
   depends on what the warmed copy holds. A range the copy can't answer is asked upstream
   and waited on, and a held `K` does not stand in for `SubscribeDrop 0..K`. If `js/net`'s
   subscriber shares the faulty pattern, fix it in the same PR.
3. **Regression test.** The repro becomes the test: no sleeps, and it fails on every run
   without the fix, since the delay seam, not timing luck, sets the order. Add a zero-delay
   case beside the delayed one. That case is the unloaded scenario of
   [the m4 quest](/quest/m4/time-keyed-warmed-relay-test.md). Fold it in: delete that quest
   in this PR, and drop its `Related` link from
   [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md). If the cause is
   in update folding or range accounting, run `/verify-subscribe`, and extend
   `rs/moq-net/verify/subscribe/` with the missing step if the model never lost an update.
4. **Check on the real surface.** Run the scenario once through two real `moq-relay`
   processes over QUIC (`rs/moq-relay/tests/integration/` has cluster fixtures), so the fix
   holds outside the mock transport.

Public API: none expected. Wire: none expected. If the fix needs a wire change, it goes in
`moq-lite-07-wip` only, with its draft updated in the same PR, and the PR runs
`just test interop --all`.

## Related

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - #9961, which this hang survives
- [Test an oldest reader behind a relay copy a latest reader filled first](/quest/m4/time-keyed-warmed-relay-test.md) - the unloaded case, folded in and deleted by this quest's PR
