# [L] Reduce shared subscription setup and repeated track passes

## Goal

For `chat` and `fanout` at 2, 8 and 16 workers, reduce futex instructions
per delivered frame against pinned unmodified main on the same hardware
and keep relay CPU per frame at or below release at each worker count.
Reduce instructions per group for bounded reads by sharing subscription
setup. Preserve drop forwarding, fills, admission, public APIs and the wire.

## Plan

[Track lock passes](https://github.com/moq-dev/moq/pull/11546) shared reads
for drift and miss judgement and for group selection and expiry. It also
parked unchanged empty drop scans. Against
[pinned main](https://github.com/moq-dev/moq/commit/66c787556e0236b95a304892c6ccc78f18f448ef),
median futex instructions per frame at 16 workers fell 22% for chat and
31% for fanout. At two workers they rose from 870 to 950 for chat and from
1,180 to 1,330 for fanout. See the
[worker sweep](/.github/release-perf.md#relay-track-contention-2026-12-13)
for all six comparisons. The
[maintainer decision](https://github.com/moq-dev/moq/pull/11546#issuecomment-7679693069)
keeps release as the CPU ceiling. The November release lacked fills and
drop forwarding. On a 64-core shared runtime, the gap from that release is far
larger: the [0.22.0 recheck](/.github/release-perf.md#0220-recheck) read
`fanout` +128 to 154% and `chat` +43% relay CPU per frame, and today's `main`
is at parity with today's release.

The remaining work applies to live and bounded subscriptions alike.

- Coalesce `TrackRun::poll_track`'s repeated drop, peek and probe passes.
  Share a guard where possible without holding the track lock across
  reentrant work. Lookups, fills and deadlines can wake without a track
  write.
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
repeating with `fanout`. Pin the main and release revisions for the sweep.
Compare relay task-clock per delivered frame in those same counter windows
against release. Check the default shared runtime separately with
`just bench-relay origin/release quic` and single-threaded counts with
`just bench-fanout`.

## Related

- [Performance audit](/quest/0.24/audit-perf.md) - reruns the release pairing after the cut
