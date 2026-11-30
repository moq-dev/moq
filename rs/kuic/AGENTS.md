`kuic` is MoQ's sans-IO QUIC state machine, a hard fork of quinn-proto. Upstream fixes are ported by hand; `README.md` lists each one and every change the fork carries.

# Performance

Every MoQ connection runs this code for every packet, so what a change costs is measured before it merges. That covers any change under `src/` that a connection or the endpoint can run. A change to tests, benches, the simulator, or docs alone skips it and says so.

- **Baseline:** the PR's merge-base with `main`, built and measured beside the head on one host in one session. `main` moves rows on its own, so a frozen commit is never the base.
- **Instructions, always:** count every row of the `endpoint`, `receive`, `sent_packets`, and `streams` targets under Callgrind (swole's `sim`), head against merge-base, from a build `mbx` did not touch. The count is exact, so its noise floor is zero. For a connection that negotiated no extension, no row is more than 1% over, and a row of a bench that runs no connection code (`schedule/*`, `sent_packets/*`) moves only if the PR changed the code it measures.
- **Hardware, when a count or the benches' `.text` moved:** cycles and instruction-cache refills per instruction on the quiet measurement host, base and head interleaved. The noise floor is that run's own A/A, the base against a second copy of its binary, and both figures stay inside it.
- **Attribute a miss before tuning it:** name the functions that moved, and remove the cause where there is one. An `#[inline(always)]` that fixed one row has moved other benches and the instruction cache.
- **A cost that is the point** (a fix that must do more, a feature its own users pay for) is stated with its figure and accepted by a maintainer on the PR. An extension's own connections are held to the budget `README.md` records for it.
- **Record** under the PR's `## Validation`: both commits, the host and its CPU, the commands, every row that moved with its change (or that none did), `.text` before and after, and the A/A noise beside each hardware figure.

`quest/m3/kuic-perf/README.md` has the procedure and the measurement host's quirks until one command replaces it.
