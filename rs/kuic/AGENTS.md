`kuic` is MoQ's sans-IO QUIC state machine, a hard fork of quinn-proto. Upstream fixes are ported by hand; `README.md` lists each one and every change the fork carries.

# Performance

Every MoQ connection runs this code for every packet, so what a change costs is measured before it merges. That covers any change under `src/` that a connection or the endpoint can run, to kuic's `Cargo.toml` (a dependency bump), or to a workspace crate kuic runs per packet (`kio`, `kongest`). A change to tests, benches, the simulator, or docs alone skips it and says so.

- **Baseline:** the PR's merge-base with `main`, built and measured beside the head on one host in one session. `main` moves rows on its own, so a frozen commit is never the base.
- **Instructions, always:** count every row of the `endpoint`, `receive`, `sent_packets`, and `streams` targets under Callgrind (swole's `sim`), head against merge-base, from a build `mbx` did not touch. The count is exact, so its noise floor is zero. With every opt-in, off-by-default extension off (multipath today), no row is more than 1% over, and a row of a bench that runs no connection code (`schedule/*`, `sent_packets/*`) moves only if the PR changed the code it measures.
- **Hardware, when a count or the benches' `.text` moved:** cycles and instruction-cache refills per instruction, and time per iteration (Criterion's own estimate of the benches' thread-CPU time, from normal runs, plus the paired QUIC relay rounds), on the quiet measurement host, base and head interleaved. A fixed-duration run's total time cannot show a slower row, since it runs fewer iterations in the same time. Where a binary's pages land moves cycles per instruction by up to 9% between byte-identical copies, so the noise floor is that run's own A/A: several copies of each side's binary, base and head alike, compared as distributions. The head's figures stay inside it.
- **Attribute a miss before tuning it:** name the functions that moved, and remove the cause where there is one. An `#[inline(always)]` that fixed one row has moved other benches and the instruction cache.
- **A cost that is the point** (a fix that must do more, a feature its own users pay for) is stated with its figure and accepted by a maintainer on the PR. A connection that negotiated an opt-in extension is held to the budget the PR or quest that adds the extension records.
- **Record** under the PR's `## Validation`: both commits, the host and its CPU, the commands, every row that moved with its change (or that none did), `.text` before and after, and the A/A noise beside each hardware and timing figure.

`quest/m3/kuic-perf/README.md` has the procedure and the measurement host's quirks until one command replaces it.
