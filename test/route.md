# Comparing routing changes

Run the fixed checks and capture the same tables on both revisions (`just test route-sweep`
and `just test route-bench` wrap the sweep and benchmark commands below, including
`multicast::benchmark_*`). The simulators use ordered sessions and a simulated clock.

```sh
just rs test -p kixel-net -E 'test(/^route::/)'
just test route-sweep
just test route-bench
```

Or run targeted ignored benchmarks directly:

```sh
just rs test -p kixel-net --run-ignored only --success-output immediate \
  -E 'test(benchmark_anycast_priority) | test(benchmark_prefix_discovery) | test(benchmark_warmth_tracks)'
```

## Correctness

[Prefix anycast](../rs/kixel-net/src/route/tests/anycast.rs) checks the shipping
router for requests pinned to an identity. Each relay watches the prefix.
After each change settles, the reference uses only open links and live
publishers. It finds the longest effective prefix, newest epoch and cheapest
path to any eligible publisher. It accepts ties. The simulation checks the
actual forwarding hops and the claim each would serve, including after a
partition and reunion. A separate check covers the interval when the best
claim remains visible but unavailable.

The shortest-path comparison assumes positive costs, equal priorities,
unmarked peers and no drains. It does not cover selection across identities
in `moq-net`. Replay a reported seed with

```sh
MOQ_ROUTE_SEED=42 MOQ_ROUTE_CASES=1 just rs test -p kixel-net --run-ignored only -E 'test(sweep_prefix_anycast)'
```

## Measurements

- [Mixed priority](../rs/kixel-net/src/route/tests/anycast.rs) varies the cost
  and priority of a shortcut. The requesting relay's links cap every route at
  the same priority. Compare its actual cost with the cheapest physical path.
  Both include the unit cost of the publisher link.
- [Prefix discovery](../rs/kixel-net/src/route/tests/multicast_cost.rs)
  starts with a sibling prefix already announced on a ring. It checks each
  client's snapshot, updates, cancellation and fresh snapshot on rejoin.
  Each row counts logical messages between relays during that phase and
  individual claim changes delivered to clients. `idle_items` counts visible
  claims under the watched prefix after settling, summed over non-publishing
  relays with no local watcher. Transit relays count too.
- [Track sharing](../rs/kixel-net/src/route/tests/warmth.rs) runs the warm
  **prototype**. Readers alternate video renditions in file order and may
  also share an audio track. Compare a tree chosen per broadcast with
  independent runs for each track. Both charge one group per distinct
  broadcast, track and traversed link at that link's cold price. Messages
  count modeled pull and warmth signals after publication. This models
  active feeds only. It cannot predict retained cache hits, byte rates or
  playback latency. Set `MOQ_WARMTH_MESH` to an absolute path to replace the
  [example mesh](../rs/kixel-net/src/route/tests/warmth.mesh).

Traffic totals are comparisons without a pass threshold. Use
[mesh replay](mesh-replay/README.md) for real sessions and mixed releases.
