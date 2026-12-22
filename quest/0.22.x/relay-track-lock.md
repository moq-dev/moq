# [M] Reduce track lock passes for bounded reads in the relay

## Goal

Against pinned main, reduce lock passes and track model instructions per group
for bounded reads (`session_delivery_fetch_range` and `session_delivery_fetch_span`),
and explain or rule out the groups one sparse-key `chat` run lost. Preserve
drop forwarding, fills, admission, public APIs and the wire.

Non-goal: the live edge, which [the fanout ring](/quest/m4/relay-fast-path/spmc-fanout.md) replaces.

## Plan

Decided 2026-12-22 (the 2026-12-21 maintainer decision to narrow this on a win,
applied to [the spike's verdict](/quest/m4/relay-fast-path/README.md#spike-verdict)):
✅ keep only bounded reads and the lost-group recheck. The spike cut `chat` by 31%
at 4 workers and 46% at 16, and holding wakes back on the pull path gained
nothing at 4. The live `chat` and `fanout` comparison with release moved to the
ring's acceptance.

[The baseline](https://github.com/moq-dev/moq/pull/12738) transferred the
reader's admission count into its cursor and deferred gap and drop tracking
setup for caught-up reads.

- Pin main. Compare `session_delivery_fetch_range` and
  `session_delivery_fetch_span` before and after on the relay backend.
- Recheck the two-worker sparse-key `chat` run that reported 14,999 lost
  groups. If it reproduces, trace and explain the loss. The spike's 108 cells,
  sparse-key `chat` included, lost none, but none ran two workers.
- Coalesce repeated drop, peek and probe passes in `TrackRun::poll_track` for
  bounded subscriptions where possible. Both benches run on one thread, so
  contention between workers is out of scope until a run shows bounded reads
  suffer from it. Release the
  guard before reentrant work and preserve wakeups from lookups, fills and
  deadlines that need no track write.
- Check that live reads do not regress with `just bench-fanout`.

## Related

- [Performance audit](/quest/0.24/audit-perf.md) - reruns the release pairing after the cut
