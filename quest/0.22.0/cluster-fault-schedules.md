# [L] Random fault schedules run against a simulated relay cluster

## Goal

Nightly runs seeded schedules of faults against relays, publishers, and
subscribers over real QUIC on the simulated clock: partitions that heal,
relays killed and restarted, links whose bandwidth collapses behind a deep
queue, and clients that vanish. Invariants are checked throughout and once
traffic stops, a failing seed replays exactly, and a fixed set of seeds runs
on the merge gate if it stays fast.

## Plan

Decided 2026-11-13 (maintainer, /quest-plan on what testing to add): the drills (`rs/moq-relay/tests/drills.rs`) inject one fault at a chosen
moment over real sockets, and `mesh_sweep.rs` randomizes meshes over the
in-memory transport. Nothing searches fault timings over the relay's own code
and QUIC together, which is how FoundationDB, TigerBeetle, and Antithesis
find the bugs scripted tests miss.

- ✅ m4 (rejected: m1): it cannot start before the relay runs on the sim.
- ✅ The simulated soak lives here (rejected: only the
  [real-process soak](/quest/0.22.0/relay-soak.md)): after the schedule ends and
  the survivors go quiet, every table (routes, announces, sessions, cached
  groups past their age, streams, timers) returns to its baseline. Hours of
  simulated churn cost seconds, and a leak replays from its seed.

Agent's choices, for the implementer to revisit:

- Invariants during the run: no panic; a subscriber reads each group whole
  or gets an explicit drop or reset, never different bytes under the same
  identity; delivery resumes within a stated bound of a heal; one broadcast's
  faults never disturb another's.
- Faults follow `AGENTS.md`: bandwidth below the media bitrate behind a deep,
  finite queue, with a check that it overflowed. Random loss only for
  recovery correctness.
- Generate schedules with proptest so a failure shrinks to its shortest
  schedule, and print the seed.
- Prove the harness finds things: `test/drill/mutations`'s patches, applied
  one at a time, must each fail some seed within the nightly budget. Report
  which do not, since those are the drills this cannot replace. Reuse
  `test/drill/mutations` to prove sensitivity and rely on `sim_sometimes!`
  reachability assertions from [sim-assertions](/quest/0.22.0/sim-assertions.md)
  for continuous coverage rather than maintaining a separate persistent patch
  set for simulated schedules.
- Build on `rs/moq-relay/tests/integration/quic_sim.rs`: a relay serves a
  moq-tokio `Server` whose `server::Config::sim` binds it on a
  `quic::driver::sim::Host`, peers dial through `cluster::Options::sim`, and
  clients through `client::Config::sim`, all on one `Network`.
- No turmoil or madsim: `kio::clock::sim` and `kuic::sim` already give a
  seeded scheduler and network with no shims.
- Run each case through `kio::clock::sim::Replay` (with
  `kio::clock::sim::replayable!()` in the test binary), so std hash order and
  tokio's `select!` order replay from the seed too, with each case and each
  proptest shrink step in its own fresh process.
- Keep host time out of the run: the QUIC fixture's certificate takes its
  validity from `now_utc()` (`rs/moq-crypto/src/tls/mod.rs`), which can change the
  certificate's length and so the datagram sizes the simulated links
  schedule. Use fixed certificate material and simulated TLS time.

Public API: none. Wire: none.

## Required

- [Add sim_always! and sim_sometimes! assertions with Replay aggregation to kio](/quest/0.22.0/sim-assertions.md) - proves declared fault and recovery paths fire across seeded `Replay` schedules
- [moq's sim suites run under adversarial schedules](/quest/0.22.0/sim-adversarial-sweep.md) - clears live `kio::clock::sim` scheduler and lost-wakeup findings first
