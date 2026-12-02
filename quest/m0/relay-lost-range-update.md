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

Reproduced 2026-12-01 in the downstream app's load test, and the cause is narrowed to the
middle relay's route switch (moq-dev/moq#10176):
- The test chains three relays, not two: the readers' relay (A), a stand-in CDN relay run
  inside the test process, and the publisher's relay (B). The trace above covered A and B
  only, so "the upstream relay never decoded the update" was B, one hop past the untraced CDN.
- Recipe: the app's `chains::chains` at moq `fcff8f5c96` (the newest pin the app builds
  against; later moq renamed `moq-sock`), with the app's workaround reverted (`whole` reads
  `Range::ALL` again), `RUST_LOG` passed to the daemons, and a `tracing_subscriber` installed
  in the test so the CDN logs. Runs go one at a time under macOS `taskpolicy -c background`,
  with no busy loops, at about 50 s each. `it never said "playing"` failed 2 of 269 runs.
- The traced failure: A flushed both updates (`remove [0], add [ALL]`, then
  `add [Absolute(0)..Absolute(K)]`) at once. The CDN decoded and applied both, and answered A
  with range 1 starting at `K` and range 2 (`0..K`) starting at 0. It then forwarded only
  `remove [1], add [Time(K)..]` and `remove [0]` upstream. It never asked B for anything
  below `K`, and never sent A a drop for `0..K`. A's reader got the start at 0 and group `K`,
  and waited at key 0.
- Why only sometimes: as the chain starts, the publishing process's front moves the
  broadcast from a remote route to its local one, and each relay below it (B, the CDN, A)
  switches sources in turn (`Detach { source: 0, drain: false }`). In the CDN-traced failure,
  the holder's subscription reached the CDN while the new source's copy still waited on its
  TRACK_INFO. The CDN opened copies on both sources, then resumed onto the new one at group
  `K` (`group read recovering ... closed short after the route moved`) and cancelled the old
  one. In the traced passing run, the CDN never resumed this track: it asked B for
  `[ALL, 0..K]` directly and relayed B's `SKIP` for `0..K`.
- So the lost demand is history a reader adds below a resume point after the switch.
  `rs/moq-net/src/model/resume.rs` promises a backfill from the newest route for it
  ("Lowering that floor asks the newest route for them through a backfill"), yet none went
  out. Suspects: `Reader::backfill` returning on `delivered.covers(lowered)` (the reader began
  as a live join placed at `K` and reads ascending, so its delivered record may already cover
  everything below `K`), and the early returns in `Reader::backfill_gaps`.
- Ruled out by the traces: the subscriber's writer (every update flushed at once), the
  publisher's decode and fold of updates, and Range ID bookkeeping.
- Still not reproduced inside moq, at `fcff8f5c96` or at `334e78e31b`. Unit tests in
  `resume.rs` covering this did ask the new route below `K`: a switch at `K` followed by an
  edit adding `0..K`, a new copy pending its info while the reader joins, lite-07 copies whose
  upstream answers the join, and the edit split as the publisher pins it. So did an
  integration test with the publisher's relay gaining a cheaper route of the same identity
  around the holder's subscribe, over 20 ms links. Some condition of the real run is still
  missing.

Next step, no longer cut-blocking (see the 2026-12-02 decision; the open claim decides whether to pursue it before the quest moves to m3): rerun the recipe with tracing at each early return of `Reader::backfill` and
`Reader::backfill_gaps` (the reader's resume point, its delivered runs, and `lowered`) until a
failure says which return drops the backfill. That build ran 131 runs without a failure: the
switch has to land while the holder's copy opens, so look for ways to widen that window, such
as delaying the publishing process's local route. Then turn that path into a `resume.rs` test that fails without
the fix.

Guidance: fix the root cause, never by retry, timer, or timeout. Follow `REVIEW.md` -> State,
keep the AGENTS.md cache rule (the CDN may answer from its copies only what it can prove B
would), run `/verify-resume` (and `/verify-failover` if the switch itself changes), and fix
`js/net` in the same PR if it shares the pattern. Name the culprit under the PR's
`## Caused by`.

Public API: none expected. Wire: none expected. If the fix needs a wire change, it goes in
`moq-lite-07-wip` only, with its draft updated in the same PR, and the PR runs
`just test interop --all`.

## Related

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - #9961, which this hang survives
