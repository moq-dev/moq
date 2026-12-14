`kuic` is MoQ's sans-IO QUIC state machine, a hard fork of quinn-proto. Upstream fixes are ported by hand; `README.md` lists each one and every change the fork carries.

# Performance

Every MoQ connection runs this code for every packet, so instruction cost is measured before a change merges. That covers any change under `src/` that a connection or the endpoint can run, to kuic's dependencies (its `Cargo.toml`, or the root `Cargo.toml` and `Cargo.lock` where they move one), or to a workspace crate kuic runs per packet (`kio`, `kongest`). A change to tests, benches, the simulator, or docs alone skips it and says so.

- **Baseline:** the PR's merge-base with `main`, built and measured beside the head on one host in one session. `main` moves rows on its own, so a frozen commit is never the base.
- **Instructions:** count every row of the `endpoint`, `receive`, `sent_packets`, and `streams` targets under Callgrind (swole's `sim`), head against merge-base, from a build `mbx` did not touch. The count is exact, so its noise floor is zero. With every opt-in, off-by-default extension unnegotiated (receive timestamps today, multipath once it lands), every row that rose is explained, and a row of a bench that runs no connection code (`schedule/*`, `sent_packets/*`) moves only if the PR changed the code it measures.
- **No per-PR hardware benchmark:** hardware counters, swole timing, and paired relay rounds are not required per PR. A nightly kuic hardware series is planned (`quest/m4/perf/kuic-series.md`); until that dedicated runner is active, pre-release runs (`RELEASE.md`, via `just bench-kuic compare --hardware --base origin/release`) provide kuic's hardware coverage.
- **Attribute a rise before tuning it:** name the functions that moved, and remove the cause where there is one. An `#[inline(always)]` that fixed one row has moved other benches and the instruction cache.
- **Report costs:** measure and explain each increase in instruction count or memory use on the PR. An increase alone needs no separate approval and never blocks a merge. Invalid measurements still fail. A connection that negotiated an opt-in extension is held to the budget the PR or quest that adds the extension records.
- **Layout:** when changing what a connection holds, measure both production and test layouts with the command in `README.md` under Routes. Keep structural checks independent of byte ceilings.
- **Record** under the PR's `## Validation`: both commits, the host and its CPU, the command, and every row that moved with its change (or that none did).

Run it with `nix develop --command just bench-kuic count` from the head's checkout on any x86-64 Linux host: it counts all of the above against the merge-base, prints the table to paste under `## Validation` (marking each row that rose), and exits non-zero on a refused run or a miss: a control row that moved, or a negotiated row over its budget. `bench/README.md`'s kuic section has the details.
