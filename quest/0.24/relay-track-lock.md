# [L] Reduce shared track contention in the relay

## Goal

For both `chat` and `fanout`, keep relay CPU per delivered frame at or below
[release](https://github.com/moq-dev/moq/pull/11546#issuecomment-7679693069)
at 2, 8 and 16 workers on Fedora (Ryzen 9 9950X) and on the 64-worker
shared runtime on `azure-arm`. Against pinned main, reduce futex and track
model instructions per delivered frame at 2, 8 and 16 workers, and
instructions per group for bounded reads. Preserve drop forwarding, fills,
admission, public APIs and the wire.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ closed the standalone `relay-fast-path-spike` PR ([moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172)) and moved this quest to `0.24`, superseding the 2026-12-21 wait on that spike. Run the full `TrackState`/`Waiters` contention pass below when `0.24` opens.
[Profiles](https://github.com/moq-dev/moq/issues/12928) also show the track
model's own instructions roughly doubled at every worker count since before
0.22.0, while futex cost matters only from 8 workers, so cutting futex alone
misses the larger term. Judge by `chat`: `fanout` has 64 viewers, so the
64-worker run gives each worker one.

[The baseline](https://github.com/moq-dev/moq/pull/12738) transferred the
reader's admission count into its cursor and deferred gap and drop tracking
setup for caught-up reads.

- Pin main and release. On Fedora, pair instruction and lock profiles for
  `just bench-profile instructions chat "2 8 16" tokio-workers origin/main`
  and repeat with `fanout`. Compare total and futex instructions per frame
  with main and relay task-clock per frame with release in matching counter
  windows. Run `just bench-relay origin/release quic` on `azure-arm` for
  the 64-worker shared runtime.
- Recheck the two-worker sparse-key `chat` run that reported 14,999 lost
  groups. If it reproduces, trace and explain the loss before relying on
  that comparison.
- Use the profiles to reduce contention on the shared `TrackState` cell
  and `kio::channel::Waiters` for live and bounded subscriptions. Coalesce
  repeated drop, peek and probe passes in `TrackRun::poll_track` where
  possible. Release the guard before reentrant work and preserve wakeups
  from lookups, fills and deadlines that need no track write.
- Repeat the paired runs after the change. Check single-threaded counts
  with `just bench-fanout` and compare `session_delivery_fetch_range` and
  `session_delivery_fetch_span` before and after on the relay backend.

## Related

- [Performance audit](/quest/0.24/audit-perf.md) - reruns the release pairing after the cut
