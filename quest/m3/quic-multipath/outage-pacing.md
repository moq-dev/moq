# [M] BBR3 paces again after every path of a connection is cut

## Goal

A multipath kuic connection that loses every link at once, then gets one
back, resumes delivery within a few round trips, as it does after a cut of
one link. Today BBR3's pacing rate can fall to a few bytes a second across
such an outage, so a 16 KB stream waits tens of minutes on the pacer while
the path answers every keep-alive. The failover fuzz mode then cuts every
link at once, which it does not yet.

## Plan

[Failover](https://github.com/moq-dev/moq/pull/11395) round 1 added an
`Outage { ticks }` op to the `kuic-failover` fuzz mode (every link down
while time runs through one to eight timers, then those it took down come
back) and kept it out of the PR: about 0.7% of inputs (0.12% with one to
three timers) end with a stream undelivered after 2048 drain rounds, at the
failover head and at its merge-base alike. In every one checked, the path
carrying the stream is live, uncut, has room in its window, and holds data
to send, but BBR3's `pacing_rate` reads 2 B/s, so `pace` holds the next
1,200 B for about 1,192 s. The keep-alive PINGs skip the pacer and are
acknowledged, but give BBR3 no sample that raises its bandwidth model. The
op, applied in `failover::apply`, with a `paths::path_addrs()` helper that
yields `path_addr(Local(1..=MAX_LOCALS))`:

```rust
Op::Outage { ticks } => {
	let before = pair.wire.cut.clone();
	let mut links: Vec<SocketAddr> = std::iter::once(pair.client.addr).chain(paths::path_addrs()).collect();
	if let Some((_, server)) = &pair.server.conn {
		links.extend(server.paths().into_iter().filter_map(|id| server.path_remote(id)));
	}
	for link in links {
		if !pair.wire.cut.contains(&link) {
			pair.wire.cut.push(link);
		}
	}
	for _ in 0..ticks % 8 + 1 {
		pair.tick();
	}
	pair.wire.cut = before;
}
```

A new `Op` variant re-decodes every checked-in `kuic-failover` input, so
the regression inputs under `rs/kuic/fuzz/regressions/connection/` that
carry the `kuic-failover` prefix are found again with the op in place.

1. Reproduce: add the op, run seed 25 of the scratch search in the PR
   (10,000 inputs of 3,072 random bytes, `i % 3` for the limit byte) and
   take input 23, which fails in under a second.
2. Find which BBR3 state collapses (`max_bw`, `bw_shortterm`, the aged
   filter, or a sample whose interval spans the outage) and fix it in
   `kongest` as BBR's drafts handle an idle restart, so the first
   acknowledged packet after an outage restores a usable rate. Check the
   one-path case too: a single path silent that long with no idle timeout
   should hit it as well.
3. Land the op with the fix, regression inputs for what the search finds,
   and the kongest unit test that pins the collapse.

Verify: 60,000 `kuic-failover` inputs over seeds 21 to 26 with the op pass;
`just rs quic-sim`'s BBR3 sweeps unchanged; `just bench-kuic count` within
bounds.

## Related

- [Failover](https://github.com/moq-dev/moq/pull/11395)
