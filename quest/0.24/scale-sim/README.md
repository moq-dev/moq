# Audience-scale simulation

## Goal

One command on a laptop simulates a large live event on virtual time: a
publisher, a cluster of real `moq-relay`s, and as many viewers as the laptop
fits, each a real simulated-QUIC session running the real moq-net code, over
links that queue until they drop (bufferbloat). It reports each relay's cost
(instructions, memory, bytes) and the viewers' latency and stall percentiles,
so a fan-out change is benchmarked at audience scale. It runs nightly on
`main` and on demand locally, never on the PR gate.

Not included: finding correctness faults
([random fault schedules](/rs/moq-relay/tests/integration/fault_schedules.rs) own that),
and load against real hosts (`moq-bench` and
[the nightly soak](/test/soak/README.md) own that).

## Plan

Decided 2026-11-25 (maintainer, /quest-plan from a brainstorm of outlandish
improvements): ✅ an audience-scale fan-out benchmark on virtual time
(rejected: folding it into the fault schedules, whose seeds and gate differ;
drop it). ✅ Every viewer is a real simulated-QUIC session with a cheap
test-only cipher (rejected: sampled edges, where a few edge relays carry real
viewers and the rest one stand-in each; viewers as in-process moq-net
sessions without QUIC, which skips the per-session cost that matters most at
the edge). ✅ No fixed viewer target: the scenario runs at the laptop's
measured ceiling, which grows as per-viewer cost drops (rejected: 1M real
viewers on a large self-hosted runner; going back to sampled edges).

The building blocks exist: `kio::clock::sim` runs tasks on virtual time,
`kuic::sim::Link` carries datagrams over seeded, impaired links, and
`moq_tokio::quic::driver::sim::Network` binds QUIC endpoints to them (the
`test-support` feature); the relay integration harness
(`rs/moq-relay/tests/integration`) already binds listeners, cluster peers, and
viewers to that network. Not `moq_tokio::sim::Network`, which answers dials
with an in-memory pair and skips QUIC (found re-reviewing [moq-dev/moq#9591](https://github.com/moq-dev/moq/pull/9591)). `kuic` already has a plaintext crypto behind its `_fuzz` feature.

[What a simulated viewer costs](/quest/0.24/scale-sim/viewer-cost.md) comes
first, then [the event scenario](/quest/0.24/scale-sim/event.md) runs at the
ceiling it measures.
