# [L] A nightly simulated event runs a relay cluster at audience scale

## Goal

`just bench event` (or the name the bench recipes settle on) runs one publisher through a cluster of real `moq-relay`s (an origin, a middle tier, and edges) to the viewer count [the viewer-cost quest](/quest/m4/scale-sim/viewer-cost.md) measured, all on virtual time over links that queue until they drop. It reports per relay tier the instructions, memory, and bytes per delivered frame, and the viewers' latency and stall percentiles, swept over viewer count and bufferbloat depth. Nightly runs it on `main` and charts the series beside the other benchmarks, within Kixel Quest's 8 MiB metrics budget.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ gate this quest on a design step settling per-relay-tier instruction and memory attribution inside `kio::clock::sim` (after `viewer-cost.md`), because `rs/kio/src/clock/sim.rs:116-136` is a single-threaded flat executor with one `ready` queue and one global allocator, and `rs/moq-tokio/src/quic/driver/sim.rs:168-172` `Host` is purely a simulated IP/socket binder with no task groups or per-relay counters.

Before implementation starts, settle in `/quest-plan` (after [viewer-cost](/quest/m4/scale-sim/viewer-cost.md)):
- **Per-relay instruction and memory attribution:** choose between (a) adding task-group attribution hooks to `kio::clock::sim` paired with `rdpmc`/hardware-counter reads and a tagged global allocator (measuring overhead/distortion), (b) Callgrind symbol/role attribution, or (c) measuring one relay tier in isolation per run while simulating the rest.

Guidance once attribution is settled:
- Viewers join in a burst and in a trickle, both: a join storm is when a live event costs most.
- Report what the null cipher hides beside the results: per-packet AEAD and header-protection cost, and per-handshake TLS cost times the join burst's rate, measured separately (`endpoint_tls/handshake`, `endpoint_tls/one_rtt`, and `kuic`'s `crypto` bench; found re-reviewing [moq-dev/moq#9591](https://github.com/moq-dev/moq/pull/9591)).
- It never gates a merge; a regression past the series' noise files work the way the other nightly benchmarks do.

Public API: none (benchmark/sim harness; any `kio::clock::sim` attribution hook is test/bench-only). Wire: none.

## Waiting

- Maintainer (action): once [viewer-cost](/quest/m4/scale-sim/viewer-cost.md) lands, run a brief `/quest-plan` to settle how per-relay-tier instructions and memory are attributed inside single-threaded `kio::clock::sim` (verify: Plan records the attribution design and this wait is deleted).

## Required

- [A simulated viewer costs as little as its real session does](/quest/m4/scale-sim/viewer-cost.md) - the viewer ceiling this runs at
