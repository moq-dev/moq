# [M] kio's simulator replays a seed exactly, hash and select order included

## Goal

An opt-in mode of `kio::clock::sim` makes two runs of one seed take the same
schedule, poll for poll, even when the code under test iterates std
`HashMap`/`HashSet` or uses tokio's `select!`. A test binary opts in, runs
each replayed case twice in fresh processes, and fails when the two runs
differ, naming the first difference. A failing
[cluster fault](/quest/m4/cluster-fault-schedules.md) seed then replays
exactly from the seed it prints.

Non-goals: no change to production builds or to code outside the opted-in
test binary; no rewrite of maps to ordered ones or of `select!` to `biased;`.

## Plan

Today `KIO_SIM_SEED` fixes kio's own scheduler, clock, and `rng`, and the
module docs promise a bit-exact replay, but two sources outside kio still
differ from run to run. A downstream sweep built on the simulator diverged on
both, found by diffing two runs of one seed and then logging every kio poll
and wake:

- **std hash keys.** std keys each thread's `HashMap` and `HashSet` from
  `getrandom` the first time it hashes. Iteration order then decides what a
  message lists and which task wakes first, so a fixed `KIO_SIM_SEED` still
  yields different schedules.
- **tokio's per-thread RNG.** It picks `select!`'s branch order (and some
  sharding, such as `watch`'s). tokio seeds it from `RandomState` plus a
  process-wide counter (`loom::std::rand::seed`), so two runs in one process
  never draw alike, even with seeded hash keys. Only a fresh process starts
  the counter at the same place.

That sweep fixed both without touching production code: its test binary
defines glibc's `getrandom` symbol, so a case's thread draws from its case
seed while every other thread forwards to the kernel (the way madsim makes
`HashMap` deterministic), and it runs each replayed case twice, each in a
fresh process of the same test binary, failing when their traces differ. Its
negative control, with the seeding disabled, fails at the first differing
request. Two processes' full poll and wake logs then matched byte for byte.

Decided 2026-12-01 (maintainer): ✅ an opt-in in kio's simulator, a seeded
per-case `getrandom` plus a fresh-process replay (rejected: ordered maps,
sorting, and `biased;` selects at every site, which change production
behavior, span many crates, and break again with each new `HashMap` or
`select!`).

Agent's choices, for the implementer to revisit:

- Opt in per test binary, never through a Cargo feature, which unification
  could turn on in a production build: for example a `kio` macro a test binary
  invokes to define the `getrandom` symbol, and a `run_seeded` variant that
  seeds the case's thread from its seed. The thread must be seeded before it
  first hashes, so the case runs on a fresh thread kio spawns.
- Linux with glibc only. On other targets the opt-in fails at setup, rather
  than running unseeded and reporting replays it cannot keep.
- The fresh-process replay re-executes the current test binary for one test
  (`std::env::current_exe` with the test's exact name) twice at once, with the
  seed and a replica marker in the environment, and compares a trace each
  writes. kio can supply the schedule trace itself (each poll and wake, by
  spawn location), which also pinpoints a divergence; a caller may add its own.
- Verify a second way: a test whose schedule depends on `HashMap` iteration
  and one on `select!` order both replay under the opt-in and both diverge
  with the seeding disabled, so the replay check is shown to catch them.
- Correct the `sim` module docs: a plain run's replay covers kio's own draws,
  and only the opt-in covers std hashing and tokio.

Public API: additive (a new opt-in in `kio::clock::sim`). Wire: none.

## Related

- [Cluster fault schedules](/quest/m4/cluster-fault-schedules.md) - its
  promise that a failing seed replays exactly needs this
- [Repeatable instruction counts](/quest/m3/repeatable-instruction-counts.md) -
  the same fixed-seed `getrandom` idea, for benchmark counts
