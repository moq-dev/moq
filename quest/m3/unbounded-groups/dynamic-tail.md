# [M] Two-relay mixed-workload measurement of the tiered live-group cache

## Goal

A measurement shows that the tiered live-group cache from [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988) keeps live media serving while bulk 1:1 traffic shares a relay's cache pool. Two `moq-relay` processes run in a chain (origin-facing relay and edge relay) carrying bulk 1:1 byte streams (TCP over `moq-socket` once it exists, otherwise single-subscriber tracks with 32 MiB groups as a stand-in) beside a 4K live fanout (about 20 Mbit/s, several subscribers per relay). The workload runs twice: once with spare RAM (an unbounded or ample `[cache]` pool) and once with a tight pool sized below the combined live tails.

The result records, per run: live subscribers' time to first frame and stalls, bulk throughput, each relay's pool usage and pinned bytes, and how many flights, warm-head starts, and refreshes the edge served. Under the tight pool, bulk bytes must shed (Tier 3) before live groups lose cached bytes their readers still need, and live joiners must keep starting from the warm head or a flight rather than failing `Evicted`. Any regression found is fixed or filed as an issue, and the numbers land in the PR body.

Non-goals: new wire extensions, changing the tier order decided in [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988), or a permanent CI job (a script under `test/` the next maintainer can rerun is enough).

## Plan

Decided 2026-12-07 (maintainer, on [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988#issuecomment-7501452371)): ✅ run the two-relay mixed-workload measurement as a follow-up before m3 closes, rather than blocking the tiered cache PR on it (rejected: holding [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988) until a two-relay setup exists).

Guidance:

- Drive the live fanout with `moq-bench --fanout` (`rs/moq-bench`) and reuse `test/steady`'s harness style (OS-assigned ports, `lib/growth.py`-style sampling) for the two relays.
- Bound the edge relay's pool with `[cache]` capacity, not host RAM limits, so the run needs no cgroup setup.
- Pin the run to a few cores with `taskset` and run it through `quest gate`; other agents share the host.

Public API: none. Wire: none.

## Related

- [Unbounded groups](/quest/m3/unbounded-groups/README.md) - parent epic owning live tails, fastest-reader pacing, and flights
- [Idle expiry evicts instead of failing Old](/quest/0.22.x/idle-expiry-evicted.md) - makes idle cache reclamation reflyable rather than terminal `Old`
- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - cross-tenant eviction policy building on these tiers
