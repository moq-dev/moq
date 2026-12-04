# [L] kio's simulator replays a seed exactly, hash and select order included

## Goal

An opt-in mode of `kio::clock::sim` makes two runs of one seed take the same
schedule, poll for poll, even when the code under test iterates std
`HashMap`/`HashSet` or uses tokio's `select!`. A test binary opts in, runs
each replayed case twice in fresh processes, and fails when the two runs
differ, naming the first difference. Under the opt-in every case runs in its
own fresh process from the start, so the run that failed is itself a
fresh-process run and its printed replay command reproduces it. A failing
[cluster fault](/quest/m4/cluster-fault-schedules.md) seed then replays
exactly.

Non-goals: no opt-in machinery (the `getrandom` override, the re-exec) in
production builds; no rewrite of maps to ordered ones or of `select!` to
`biased;`. The orders that follow heap addresses, below, do change in every
build, since no fresh process removes ASLR.

## Plan

Today `KIO_SIM_SEED` fixes kio's own scheduler, clock, and `rng`, and the
module docs promise a bit-exact replay, but other inputs still differ from
run to run. A downstream sweep built on the simulator diverged on the first
two, found by diffing two runs of one seed and then logging every kio poll
and wake; review of this plan found the other two:

- **std hash keys.** std keys each thread's `HashMap` and `HashSet` from
  `getrandom` the first time it creates a `RandomState`. Iteration order then decides what a
  message lists and which task wakes first, so a fixed `KIO_SIM_SEED` still
  yields different schedules.
- **tokio's per-thread RNG.** It picks `select!`'s branch order (and some
  sharding, such as `watch`'s). tokio seeds it from `RandomState` plus a
  process-wide counter (`loom::std::rand::seed`), so two runs in one process
  never draw alike, even with seeded hash keys. Only a fresh process starts
  the counter at the same place.
- **Heap addresses.** Some orders follow pointers: kio's task set sorts the
  wakes it releases by `Arc::as_ptr` (`rs/kio/src/task.rs`), and moq-net's
  cache keys equal wall-clock deadlines by track address
  (`rs/moq-net/src/model/cache.rs`). Addresses follow the allocation history
  and ASLR, so a run inside a sweep and its replay can order these differently.
  Order them by a stable per-run id (a spawn id or a per-run counter) instead.
- **Process-wide counters.** Besides tokio's, ids such as moq-net's
  `NEXT_CONSUMER_ID` advance across cases, so a case's state depends on the
  cases before it in the same process. A fresh process per case removes them
  all at once.

That sweep fixed the first two without touching production code: its test binary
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
  invokes to define the `getrandom` symbol, and a new entry point (such as
  `run_replayable`, distinct from today's `run_seeded`, which runs on the
  calling thread and whose callers depend on that) taking a
  `FnOnce() -> F + Send` closure. It seeds a fresh thread, then calls the
  closure there, so every `RandomState` the case makes, fixtures included, is
  created after seeding: std draws a thread's keys when it first creates one,
  not when it first hashes.
- Linux with glibc only. On other targets the opt-in fails at setup, rather
  than running unseeded and reporting replays it cannot keep.
- The fresh-process runner re-executes the current test binary for one test
  (`std::env::current_exe` with the test's exact name) per case, the first run
  and any shrink step included, passing the seed, `KIO_SIM_SCHEDULE`,
  `KIO_SIM_PROBE`, the case's concrete input, and a replica marker. A sweep
  may set the schedule and probe, so a replay with the seed alone can run a
  different schedule, and a shrink step keeps the seed while changing the
  input (a proptest candidate that drops a fault), so the seed alone names
  the wrong case. The input goes to the child serialized (in a file or the
  environment), and the printed replay command carries all of them.
- To prove replay, a replayed case runs as two such processes at once and
  compares a trace each writes. kio supplies the schedule trace itself (each
  poll and wake by per-run task id, with spawn locations for diagnostics,
  since tasks spawned at one site share a location); a caller may add its own.
- Verify a second way: tests whose schedule depends on `HashMap` iteration,
  on `select!` order, and on allocation order each replay under the opt-in,
  and the first two diverge with the seeding disabled, so the check is shown
  to catch them.
- Correct the replay promise in the `sim` module docs and in
  `doc/lib/rs/kio.md`: a plain run's seed covers kio's own scheduler, clock,
  and `rng`, and only the opt-in covers std hashing, tokio, and process-wide
  state.

Public API: additive (a new opt-in in `kio::clock::sim`). Wire: none.

## Closes

- [#10160](https://github.com/moq-dev/moq/issues/10160)

## Related

- [Cluster fault schedules](/quest/m4/cluster-fault-schedules.md) - its
  promise that a failing seed replays exactly needs this
- [Repeatable instruction counts](/quest/m3/repeatable-instruction-counts.md) -
  the same fixed-seed `getrandom` idea, for benchmark counts
