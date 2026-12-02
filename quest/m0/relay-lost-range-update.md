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

Decided 2026-11-30 (maintainer, /quest-run): ✅ land moq-dev/moq#10051's regression tests now, keep this quest in m0 blocking 0.22.0, and reproduce the hang next in the downstream app's load test, where it was seen, with trace (rejected: m3 to unblock 0.22.0; continuing the search inside moq)

Decided 2026-12-02 (maintainer, /quest-run, [moq-dev/moq#10180](https://github.com/moq-dev/moq/pull/10180)): ✅ no longer blocks the 0.22.0 cut, superseding the two decisions above; move this quest to m3 once its open claim ([moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176)) finishes or is released, unless that claim fixes it (`quest mv` refuses a claimed quest). The regression tests stay (rejected: keeping the cut blocked until a downstream trace, whether the maintainer or an agent takes it; the trace itself stays the open claim's call).

Evidence:
[moq-dev/moq#9961 (comment)](https://github.com/moq-dev/moq/pull/9961#issuecomment-7291663550).
A downstream load test hung 24 of 192 runs at `1518f576f7`, and still 30 of 192 with #9961
merged in. Every traced failure had the same signature. In passing runs, the drop arrives
about 10 ms after the start. One run was traced with
`RUST_LOG=moq_net=trace,moq_relay=debug`. The downstream relay served `K` from its copy and
forwarded a `0..K` range update upstream. The upstream relay never decoded that update, and
answered a different update on the same subscription instead. Only one run was followed, so
the exact line is unconfirmed. The downstream app's readers were a holder joining
`Live { min: 30 s, max: None }` and a second reader asking `Range::ALL`, both ascending, read
`ordered()`, on a track keyed in milliseconds with a 30 s max age.

Done in [moq-dev/moq#10051](https://github.com/moq-dev/moq/pull/10051), with no fix: the
scenario's regression tests, and no reproduction. That PR landed:
- `rs/moq-net/tests/integration/time_keyed_start.rs`: the reader reads the first group first,
  never a gap below it, behind two relays whose downstream copy a live join warmed, read
  in-process, through one client session, or through two, with the group written before or
  after the holder subscribes. A second case runs those under seeded `support/schedule.rs`
  poll holds.
- `rs/moq-relay/tests/integration/quic_sim.rs`: the same through two real `moq-relay`s over
  simulated lossy QUIC on `moq-lite-07-wip`, on a track that keeps every group, so only the
  upstream relay's answer says what lies below `K`.

All three hang when the upstream relay drops every update it decodes on a serving
subscription, naming the step that stalled.

Not reproduced, at `HEAD` (`fcff8f5c96`) or at `1518f576f7`:
- moq-net mock: about 4,000 runs over the three reader shapes, one-way latencies 0 to 100 ms
  per hop, a publisher appending every 5 or 33 ms, seeded poll holds (chance up to 900/1024,
  holds up to 200 passes) under the `fifo`, `random`, and `pct` schedulers, a one-message
  stream buffer on the relay hop, and the upstream relay's driver gated while the downstream
  writes. `KIO_SIM_PROBE=1` found no lost wakeup at zero latency.
- QUIC sim through real `moq-relay`, on `moq-lite-07-wip` with a track that keeps every
  group: 900 seeds under the three schedulers with 5% loss, at `HEAD`. Runs on the default
  version (no SUBSCRIBE_UPDATE), or under a 30 s max age (the copy can judge `0..K` stale
  alone), are not evidence.
- Real loopback QUIC, two in-process relays on an 8-worker tokio runtime pinned to one core
  with `taskset`, on `moq-lite-07-wip` under a 30 s max age: 400 rounds at `HEAD`, all reading
  group `K` first.

What the sim can't reach: the poll holds reorder whole task polls, never two threads inside
one poll, and the mock never drops bytes. The one setup that has shown it is the downstream
app's load test (`chains::chains`), 16 copies at once beside 40 busy loops, with each relay its own
process.

Next step, no longer cut-blocking (see the 2026-12-02 decision; the open claim decides whether to pursue it before the quest moves to m3): reproduce the hang in the downstream app's load test. Run `chains::chains` at moq
`1518f576f7` with the app's workaround reverted (it now starts a timed output's whole read
30 s back instead of at the oldest group), its processes pinned with `taskset` rather than
beside busy loops, and both relays at `RUST_LOG=moq_net=trace`. From a failing run's trace,
find where the downstream relay's `0..K` update goes missing on the subscribe stream: whether
its write completes, and whether the upstream relay decodes and applies it. The `encoding`
trace fires at buffer time, before the flush, and nothing at `1518f576f7` traces a flush that
succeeds, so add temporary tracing of each nonempty flush, with its stream and byte offset,
to tell a pending flush from a completed write. Then turn that order into a deterministic
seam in the moq tests above, which must hang without the fix.

Guidance, once it reproduces: fix the root cause, never by retry, timer, or
timeout. Suspects (none confirmed): `SubStream::edit` advancing `live` before the update is on
the wire, the `deferred` re-read in the serve loop, and a `poll_flush` error dropping the
buffered update (`rs/moq-net/src/lite/subscriber.rs`); `RequestServe` folding updates before
the reply serves (`rs/moq-net/src/lite/publisher.rs`); and Range ID bookkeeping
(`lite::LiveRanges`). Follow `REVIEW.md` -> State, keep the AGENTS.md cache rule, run
`/verify-subscribe` if the cause is in update folding or range accounting, and fix `js/net`
in the same PR if it shares the pattern. Name the culprit under the PR's `## Caused by`.

Public API: none expected. Wire: none expected. If the fix needs a wire change, it goes in
`moq-lite-07-wip` only, with its draft updated in the same PR, and the PR runs
`just test interop --all`.

## Related

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - #9961, which this hang survives
