# Fan-out

Relay instruction counts move with host load (see [Instructions](../profile/README.md#instructions)), which
hides steps of a few percent. `just bench-fanout` counts the chat fan-out
without a relay process or sockets, so the counts are the code's alone:

```bash
nix develop --command just bench-fanout origin/main
nix develop --command just bench-fanout "" "model" "1 512"
```

Each scenario runs every subscriber count on one thread. `model` and `session`
run by default:

- `model`: one finished group a cycle through the track model, which every
  subscriber takes before parking again, as moq-net's `track_fanout_group`
  bench does. It builds against every revision since
  [moq-dev/moq#8961](https://github.com/moq-dev/moq/pull/8961) started groups at a
  timestamp; an older revision reports it unsupported.
- `session`: one publisher session into a relay origin and one viewer session
  out of it per subscriber, over `transport::memory`, on one current-thread
  runtime. It counts the publisher, relay, and viewer sessions together, but no
  QUIC: in-tree qmux, receive leases, and crypto only show in relay counts. It
  builds against every revision since
  [moq-dev/moq#9386](https://github.com/moq-dev/moq/pull/9386) made `proxy` an
  `origin::Config` field, which its relay origin sets; an older revision reports it
  unsupported.
- `group`, on request: every subscriber drains one finished 512-frame group in
  object batches through the relay's private reader, as moq-net's
  `group_relay_objects/plain/512/*` bench does, so that bench's cost is counted
  without its wall-clock noise. Revisions before the `fuzz::ObjectBatch` helper
  report unsupported; historical frame-batch counts remain in the bisect report.

Each `bench/fanout/<scenario>` crate builds against each base's and the current
tree's own crates and lock, with a feature selecting the group-write API that
revision's moq-net has, `BENCH_BUILD_JOBS` at a time, into
`target/bench/fanout/`, or
`BENCH_FANOUT_TARGET` where a build cache might evict that during a long sweep. Each
count pins the harness to one CPU (`BENCH_FANOUT_CPU`, by default the last
allowed one) and takes its user instructions from `perf stat` for a run of
zero cycles and one of many; the difference over the groups delivered is
`fanout-summary.json`. Each process draws its own hash seeds, which move a
count by up to about 0.5%, so each is the median of three. `BENCH_FANOUT_CALLGRIND=1`, with `valgrind` on `PATH`, also keeps
callgrind outputs of both runs under `fanout/<revision>/<scenario>/callgrind/`;
`python3 bench/fanout.py functions ZERO FULL UNITS` ranks functions by
instructions per group, and `python3 bench/fanout.py compare BASE CURRENT
SUBSCRIBERS` ranks what moved between two revisions' `callgrind/` directories. `BENCH_FANOUT_VERSION` picks the session's protocol
version (default `moq-lite-07`; `moq-lite-06` runs too).
