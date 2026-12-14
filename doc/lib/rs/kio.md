---
title: kio
description: Async primitives, and one clock for time, timers, and deterministic tests
---

# kio

[![crates.io](https://img.shields.io/crates/v/kio)](https://crates.io/crates/kio)
[![docs.rs](https://docs.rs/kio/badge.svg)](https://docs.rs/kio)

The "easy async" primitives the other crates poll through, and `kio::clock`:
one clock for reading time and arming timers, so the same code runs on tokio
and in a simulator that tests drive.

## The clock

`kio::clock::Instant` is a monotonic instant, counted in nanoseconds from the
clock's origin, with the methods of `std::time::Instant`. It has no `+` or `-`
with a `Duration`, which would panic past the clock's range: pick
`checked_add`/`checked_sub`, or `saturating_add`/`saturating_sub`, which stop
at the clock's last instant (centuries out) or its origin. `Wall` is wall
time from the same clock. It is a separate type because wall time can step
forward or back without any time passing, so it never measures elapsed time.

Async code reads the ambient clock: `now()`, `wall()`, `sleep()`,
`sleep_until()`, `timeout()`, `interval()`, and `drive()` resolve to the
current runtime's clock. That is tokio's, including paused tokio. Nothing is
plumbed through. Every unpaused runtime and every plain thread share one
clock, so their instants compare. A paused tokio runtime has its own clock,
and its wall time moves with its instants. The simulator is its own clock
too. A runtime that reads the time itself, like a moq-uring worker, enters a
`Deadlines` queue on its thread, and the ambient clock is that queue.

Host timers need the `runtime` feature, which is off by default so a kio user
that never waits on the host clock compiles no runtime backend:

```toml
[dependencies]
kio = { version = "0.7", features = ["runtime"] }
```

Instants from different clocks don't compare. On native, `Instant::into_std()`
and `Instant::from_std()` convert at a third-party API that takes
`std::time::Instant`, through the runtime clock's origin. That is exact on a
running clock, and keeps only durations on paused tokio or the simulator.

`kio::clock::Clock::current()` captures the ambient clock, and the handle keeps
reading that clock from any thread or runtime. Stamp with it when one timeline
is shared by calls that may come from different contexts. A moq-mux broadcast
does this: it stamps every track on the clock it was created under. Its
`suspended()` is how long the host has slept, which the monotonic instant does
not count, so elapsed time across a suspend is the instants' difference plus its
growth.

## Caller-driven code

A state machine polled as `poll(now, waiter)` never reads a clock. It owns a
`Deadlines` queue and arms `Deadline`s on it. Each poll advances the queue to
`now`, polls its work, then parks, which returns the earliest deadline as the
instant to be polled by. `drive()` runs such a machine on the ambient clock.

To test one directly, step a `Manual` clock and pass `manual.now()` in.
`advance()` moves both instant and wall time. `step_wall()` moves only wall
time, so a test can show that a clock correction never creates elapsed time.

Code that reads the ambient `wall()` or `origin()` instead, such as token
stamping, runs inside a queue made with `Deadlines::with_wall(now, wall)` and
entered. Its wall time moves with the instants the queue is handed, and needs
no runtime or installed clock, so a plain `#[test]` can drive it.

## Testing on the simulator

The `sim` feature adds a single-threaded, deterministic executor. Enable it
for dev-dependencies only:

```toml
[dev-dependencies]
kio = { version = "0.7", features = ["sim"] }
```

```rust
use std::time::Duration;

#[kio::test]
async fn gives_up_after_five_seconds() {
    let task = kio::clock::sim::spawn(async {
        kio::clock::timeout(Duration::from_secs(5), std::future::pending::<()>()).await
    });
    assert!(task.await.unwrap().is_err());
    assert_eq!(kio::clock::now(), kio::clock::Instant::ZERO.saturating_add(Duration::from_secs(5)));
}
```

Inside the simulator the clock starts at `Instant::ZERO` and 2025-01-01 UTC
(`Manual::WALL_START`), like a new `Manual`. Time moves only when every task
has stalled: the clock jumps to the earliest armed timer, so a test of a 30
second timeout takes no real time. A run where every task is parked and no
timer is armed panics as a deadlock instead of hanging. `sim::advance()` and
`sim::step_wall()` move time by hand, `sim::set_drift(ppm)` runs the wall clock
off the instant as a host oscillator runs off UTC, `sim::suspend(duration)`
sleeps the host, moving wall time but not the instant, and `sim::attach(&deadlines)` keeps a
`Deadlines` queue in step until it drops.

Draw jitter and other randomness from `kio::clock::rng()`. Inside the simulator
it comes from one seed per run, picked at random or set with `KIO_SIM_SEED`.
On panic, `sim::run` prints the seed. Set `KIO_SIM_SEED` to that value to
replay the simulator's schedule, clock, and `rng()` draws. A sweep that derives
its own seeds passes each to `sim::run_seeded(seed, future)` and must report
the failing seed itself. Outside the simulator `rng()` is rand's thread generator.

The seed alone does not cover the code under test's other randomness: std's
`HashMap` and `HashSet` iteration order, tokio's `select!` branch order, and
counters that earlier runs in the same process advanced. For a failing seed
that replays exactly, poll for poll, run each case through `sim::Replay`
(Linux with glibc):

```rust
kio::clock::sim::replayable!();

#[test]
fn sweep() {
    // Each case runs here, in a fresh process of this test binary.
    let replay = kio::clock::sim::Replay::new(|faults: Vec<Fault>| run_case(faults));
    for seed in 0..16 {
        replay.run(seed, &faults_for(seed));
    }
}
```

`replayable!()` defines the test binary's `getrandom`, so the thread running a
case draws std's hash keys and tokio's generator from the case's seed. Never
invoke it in a library or production binary. `Replay::run` serializes the input
and runs the case twice at once, each in a fresh process of the test binary, and
fails naming the first poll, wake, or output where the two differ. A case that
fails prints a command that replays it in another fresh process. A property test
that shrinks calls `run` once per candidate, so every shrink step runs fresh too.
`sim::trace(note)` adds the case's own lines to the schedule the two runs must
agree on.

### Simulation assertions

`kio::sim_always!(cond, "site")` and `kio::sim_sometimes!(cond, "site")` mark
invariants and edge cases in library code. With kio's `sim` feature enabled for
tests and benchmarks, a false `sim_always!` panics naming its site. The run
fails even if the task catches the panic. A true `sim_sometimes!` records a hit
inside a simulated run, excluding extra polls by the lost-wakeup probe.
Without `sim` both macros type-check their arguments and compile to nothing.

A sweep names the sites it must reach, observes its runs, and fails if a refactor
left one dead:

```rust
let mut sites = kio::clock::sim::Assertions::new(["retried", "reconnected"]);
sites.observe(|| {
    for seed in 0..16 {
        replay.run(seed, &faults_for(seed)); // or sim::run_seeded(seed, ...)
    }
});
sites.verify(); // panics naming each site no run hit
```

`observe` counts runs on the calling thread. For each `Replay` case it counts
one replica's hits after both fresh processes agree.

## Driving a tokio runtime by hand

Paused tokio and the simulator both jump to the next timer once everything
idles. A harness outside the runtime, like a Python test loop driving the
bindings, needs time that moves only when it says so. The `manual` feature adds
`Manual::install(&handle)`, which makes a `Manual` clock the ambient clock of
one tokio runtime. Its timers fire only when the returned handle's `advance()`
reaches them, and other runtimes and threads keep the host clock. The Python tests'
`Clock` (`py/moq-rs/tests/clock.py`) wraps it in builds made with moq-ffi's `testing` feature.

Tests that do real I/O (sockets, browsers, codecs) can't use the simulator.
They wait on events and use the host clock only for a watchdog.

API: [docs.rs/kio](https://docs.rs/kio).
