# [M] BBR3's pacing rate recovers once it collapses

## Goal

A kuic connection whose BBR3 pacing rate collapses gets a usable rate back
within a few round trips, so a stream it holds data for is delivered. Today
the rate can fall to a few bytes a second and stay there: the sender's
pacing deadline moves further out at every poll, so a 16 KB stream never
goes, while the path answers every keep-alive. Then the failover fuzz mode
also cuts every link at once, which it does not yet.

## Plan

The collapse is not specific to outages or multipath (round 2 bug hunt of
[Failover](https://github.com/moq-dev/moq/pull/11395), checked again at its
head):

- **It needs no cut.** The `kuic-hostile` mode's honest runs reach it with
  no link down: 11 of 12,000 inputs of 4,096 bytes fail at the failover head
  (seeds 70000 to 71499, eight inputs each), and 9 of those 11 also fail at
  its merge-base.
- **It is permanent.** In one trace the deadline was further away after
  4.7 simulated hours. It is not a wait of tens of minutes.
- **Signature:** on the stuck sender's data path, which is live and uncut,
  `cwnd` is 4 packets, RTT is 0 ns, and the pacing deadline is 1,450 to
  2,900 s out and moves forward at every poll. Some traces have no lost
  packet on that path.
- **Only the fuzz harness reaches it so far.** It has no latency. At 20 ms
  latency on `tests::util::Pair` it did not appear, with blips of 30 ms to
  10 s, a fresh path losing its first burst, or a backup idle for an hour.
- **Nightly's `connection` fuzz job can hit it.** `kuic-failover` inputs
  over about 3,100 bytes reach it. Seed 40163 (limit 2, fourth input) and
  seed 44237 (limit 0, first input) of the generator below fail, in debug
  and release, at the failover head too. That generator is
  `StdRng::seed_from_u64(seed)`, limits 0 to 2 with four inputs each, each
  `[limit]` plus 4,096 random bytes. 300,000 inputs of 4,096 to 8,191
  bytes from seeds 41 to 55 of the PR's search all delivered.
- **It holds back a failover change.** Gating the oldest-unacknowledged
  probe timeout on open paths, not paths held, sends the checked-in input
  `rs/kuic/fuzz/regressions/connection/crash-7992bebe3c17619c862a03f60006b1902da2c7a9`
  into it: `Conn::pto_time_and_space` still counts an abandoned path while
  it drains.

[Failover](https://github.com/moq-dev/moq/pull/11395) round 1 added an
`Outage { ticks }` op to the `kuic-failover` fuzz mode and kept it out of
the PR. The op takes every link down while time runs through one to eight
timers, then brings back those it took down. About 0.7% of inputs (0.12%
with one to three timers) end with a stream undelivered after 2048 drain
rounds, at the failover head and at its merge-base alike. In every one
checked, the path carrying the stream is live, uncut, has room in its
window, and holds data to send, but BBR3's `pacing_rate` reads 2 B/s, so
`pace` holds the next 1,200 B for about 1,192 s. The keep-alive PINGs skip
the pacer and are acknowledged, but give BBR3 no sample that raises its
bandwidth model. The op goes in `failover::apply`, with a
`paths::path_addrs()` helper that yields
`path_addr(Local(1..=MAX_LOCALS))`:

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

1. Reproduce without the op first: replay `kuic-failover` seeds 40163 and
   44237 above, and the `kuic-hostile` seeds, at 0 ns and at 1 ms of
   latency, to learn whether a zero RTT sample is what lets it in.
2. Find which BBR3 state collapses (`max_bw`, `bw_shortterm`, the aged
   filter, or a sample whose interval spans the outage) and fix it in
   `kongest`, as BBR's drafts handle an idle restart, so the first
   acknowledged packet after a collapse restores a usable rate. Check the
   one-path case too.
3. Add the op, run seed 25 of the PR's scratch search (10,000 inputs of
   3,072 random bytes, `i % 3` for the limit byte), and take input 23,
   which failed in under a second before the fix.
4. Land the op with the fix, regression inputs for what the searches find,
   and the kongest unit test that pins the collapse. Then gate
   `Conn::pto_time_and_space`'s oldest-unacknowledged rule on open paths
   (`paths.len() > 1 + abandoned`).

Verify: 60,000 `kuic-failover` inputs over seeds 21 to 26 with the op,
72,000 of 4,096 bytes over fresh seeds, and 12,000 `kuic-hostile` inputs
over seeds 70000 to 71499 pass; `crash-7992bebe...` passes with the open
path gate; `just rs quic-sim`'s BBR3 sweeps unchanged; `just bench-kuic
count` within bounds.

## Related

- [Failover](https://github.com/moq-dev/moq/pull/11395)
- [Recovery after persistent congestion](https://github.com/moq-dev/moq/pull/11901) - fixes the inflight bound after a loss. The zero-RTT pacing stall here can occur without loss.
