# [L] A live subscriber's track passes stop meeting on the track lock

## Goal

The relay's publisher serves a live subscriber's track side without
contending for the track's shared state lock: in `chat` and `fanout`, futex
instructions per delivered frame fall to `release`'s level (about 2.3k and
12.6k on 8 workers) at 2, 8, and 16 workers, and relay CPU per frame is no
higher than `release`'s. Drop forwarding and fills behave as before. Nothing
here changes an API or the wire.

## Plan

Found by [Relay CPU](https://github.com/moq-dev/moq/pull/8979), which
recorded the numbers in
[release-perf.md](/.github/release-perf.md#relay-cpu-2026-11-16) and accepted
the rest of the cost for the cut.

Decided 2026-11-17 (maintainer, on
[moq-dev/moq#8979](https://github.com/moq-dev/moq/pull/8979#issuecomment-6937624164)):
the cut does not wait on this; it follows the cut in m3. Rejected: moving it
to m2.

Facts:

- Every subscriber of a track wakes on each group at once. Its
  `TrackRun::poll_track` (`rs/moq-net/src/lite/publisher.rs`) then runs three
  passes per group (the arrival, the pass after serving it, the finish),
  forwarding drops five times (`Subscriber::poll_drop_probing`) and judging
  misses six (`Cursor::probe`, `Misses::judge`). Each takes the track lock
  separately for the drift edge (`Cursor::poll_drift`), the judgement, and the
  drop cursor (`DropCursor::next`), and the read path takes it again
  (`poll_peek_group`, `take`, `forget_past_budget`).
- On 8 tokio workers, `chat`'s futex instructions per frame were 2.3k on
  `release`, 8.5k on `main`, and 4.7k once the drop poll stopped reading the
  stale revision it rarely needs. `fanout`'s were 12.6k, 33.8k, and 32.9k:
  its 64 subscribers per track contend in the passes themselves, and its
  forward-drop path is 65k instructions per frame, 30% of the relay.

Approach, in order of reach:

- A pass that changed nothing judges nothing: the drop cursor keeps the track
  version (`kio::Channel::version`, as `kio::Watch` does) its last pending
  judgement saw, with the cursor inputs it read (`next_key`, the floor, the
  window's revision, the record, cuts, the subscription's budget), and parks
  again at an unchanged version without the lock. A pending deadline (the
  misses' deferred gaps, `watch_wall`) wakes without a version change, so a
  cursor waiting on one judges again.
- One pass takes the lock once: the drift edge, the judgement, the drop
  cursor's next run, and the read path's peek (`poll_peek_group`, `take`,
  `forget_past_budget`) share one guard, coalescing `poll_track`'s repeated
  drop, peek, and probe passes.
- A subscription registers only what it uses: its `DropCursor`
  (`rs/moq-net/src/model/track/cursor.rs`), `Misses`, and eviction inbox
  (`rs/moq-net/src/model/track/miss.rs`) exist once a drop or miss does, not
  at setup.
- Setup counts admission once: a reader's `admits::Counted`
  (`rs/moq-net/src/model/track/admits.rs`) moves from its placeholder to its
  cursor without the redundant `Admits` lock round trips each step takes now.

Coalescing passes, registering lazily and counting admission once also
address most of a lite-07 bounded read's accidental cost:
[moq-dev/moq#11571](https://github.com/moq-dev/moq/pull/11571) measured each
exact one-group `SUBSCRIBE` through the full `TrackRun` setup, and the rest
is accepted in
[release-perf.md](/.github/release-perf.md#lite-07-bounded-reads-2026-12-13).
Rerun `session_delivery_fetch_range` and `session_delivery_fetch_span` on the
relay backend before and after.

Measure futex and total instructions per frame in both workloads with
`just bench-profile instructions chat "2 8 16" tokio-workers origin/main`,
and relay CPU with `just bench-relay origin/release quic`, both before and
after; `just bench-fanout` checks the single-threaded count did not grow.

## Related

- [Performance audit](/quest/0.22.x/audit-perf.md) - reruns the release pairing after the cut
