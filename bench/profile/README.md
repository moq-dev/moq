# Relay profiles

Profile the relay under a workload, in one or more capture modes: `lock`
(worker mutex waits by stack), `cpu` (CPU stacks of every relay thread),
or `heap` (jemalloc retained heap and allocation churn):

```bash
nix develop --command just bench-profile lock
nix develop --command just bench-profile "cpu heap" fanout-heavy "4 16"
nix develop --command just bench-profile "cpu heap" audio "4 16" io-uring-workers
nix develop --command just bench-profile cpu chat 4 io-uring-workers origin/main
nix develop --command just bench-profile cpu chat 4 tokio-workers "" ws
```

This is an on-demand diagnostic, with captures kept in the local run directory.
It builds the relay with `[profile.profiling]` and frame pointers, then runs
the workload over the selected transport (`quic` by default, or `ws`, `wss`,
`tcp`, or `tls`) on the selected runtime (`tokio-workers` by default, or
`io-uring-workers`) at each count twice per mode: an unprofiled control, then a
profiled run, so the throughput and CPU difference shows the profiler's overhead. Each mode captures only the relay process, never the load
generator, during the profiled run's 5 s steady window, the same window as the
summary's throughput. Linux only. Both runtimes use the runtime comparison's
feature build; io\_uring uses its kernel support check too. Readiness verifies the
selected backend and exact worker count from the relay's actual thread names,
retained as `runtime.json`, before the generator starts.

The optional final argument selects a base revision. The current harness builds
it in a temporary worktree and drives both revisions with the current generator,
sampler, workload and capture settings. This also works when the base's own
profiling harness has no runtime selector. Results live under `relay/base/` and
`relay/current/`, with one unprofiled control per revision, worker count and mode.

## Lock wait

During the profiled run's steady window, `perf record` samples every
worker switch-out (the `context-switches` event with a period of 1) with a
DWARF-unwound stack, plus each switch-in, so every off-CPU interval has an
exact duration. glibc's `syscall` wrapper keeps no frame pointer, so
frame-pointer unwinding alone would drop the contended lock; without
frame pointers in the relay, perf's DWARF unwinder stops at the first relay
frame. Both are needed. An interval counts as a mutex wait only when the worker is blocked in
the futex under parking_lot's `RawMutex::lock_slow` (`kio::Lock`) or std's
`Mutex::lock_contended`. Condvar,
allocator and parking waits are counted separately, and spinning is excluded.
CPU runs from each switch-in to the sampled switch-out, where the next wait
begins, clipped to the same recorded window as waits.
`/proc` schedstat only identifies workers that slept throughout: a silent worker
whose counter advanced is ambiguous and refused. A worker with switch records
but no sampled switch-out is refused too. `lock.json` version 4 uses this
recorded CPU denominator; wait/CPU can exceed one.
The relay's shared Tokio runtime (`tokio-rt-worker`, which its blocking pool shares, and
`moq-tokio`) and main thread (`moq-relay`) are captured beside the QUIC workers. The table's wait
covers them all. The runtime's threads come and go, so one that exits or is barely seen in the
window is listed under `ambiguous` instead of refused, and the table says how many it left out.
Switch records that stop alternating refuse the capture on any thread.
`lock/mutex.folded` holds the blocking stacks, weighted by microseconds
waited, in flamegraph folded format.

On an arm64 host with SVE, perf's DWARF unwinding requests the SVE `VG`
register, which the kernel refuses for a software event, so the lock recording
fails to open; profile lock waits on x86.

## CPU

`perf record` samples every relay thread with the `cpu-clock` event at 999 Hz,
unwinding by frame pointer. Kernel time stays in the profile as a `[kernel]`
leaf under the user stack that entered it, so `sendmsg` and `recvmsg` cost
lands on its caller; kernel frames themselves are discarded. A frameless libc
leaf (`memcpy`, the syscall wrappers) hides only its direct caller.
`cpu/cpu.folded` holds the stacks in flamegraph folded format, each rooted at
the thread's role (`kuic-0..N` fold into `kuic`). `cpu/cpu.json`
counts samples per thread; its `sampled_cores` should track the host sampler's
relay CPU, which shows the capture saw the whole process. A capture without
resolved MoQ frames is refused.

The lock and CPU modes sample in kernel context, and per-thread ring buffers exceed
the unprivileged locked-memory limit, so the recipe refuses before building
until `perf_event_paranoid` is -1. A recording that still drops events is
refused rather than reported.

```bash
sudo sysctl -w kernel.perf_event_paranoid=-1
```

Profile on the maintainer's 24-core `desktop` workstation only while it is quiet,
with no other agents running and load near zero, since other work on the
host shows up as lock waits and CPU the relay did not cause.

## Instructions

Count instructions and cycles (user and kernel) per delivered frame, with
fixed-period instruction stacks for source attribution:

```bash
BENCH_RELAY_CPUS=4-7 BENCH_GENERATOR_CPUS=0-3 BENCH_RUNTIME_ROUNDS=5 \
  BENCH_INSTRUCTION_PERIOD=10000019 \
  nix develop --command just bench-profile instructions chat 4 io-uring-workers cdff3c8f95
BENCH_RELAY_CPUS=4-7 BENCH_GENERATOR_CPUS=0-3 \
  nix develop --command just bench-profile instructions video 4 tokio-workers cdff3c8f95
# A bisect step: every listed base and the current tree, rotated in each round.
BENCH_RELAY_CPUS=4-7 BENCH_GENERATOR_CPUS=0-3 BENCH_GENERATOR=21d6da9fc1 \
  nix develop --command just bench-profile instructions chat 4 io-uring-workers "fe722cec9f 2d73eea67d e84ffb3de3"
```

Choose disjoint allowed CPU sets, with at least one relay CPU per worker.
Hybrid CPUs require performance cores, and count their `cpu_core` events.
The relay and generator keep these affinities for every revision. Instructions
mode runs alone. It accepts `perf_event_paranoid=1` or lower and probes the
requested counters and recording buffers before building. Each CPU gets up
to 64 data pages plus a metadata page within the host's perf and locked
memory budgets.

Each base builds into its own target under `target/bench/revisions/<sha>`,
from a detached worktree at `.tmp/bench-revisions/<sha>` that later runs keep
using, so a later run reuses that build without a compiler cache. The revisions build side by side on every allowed
CPU, since fat LTO links on one thread, `BENCH_BUILD_JOBS` (default 4) at a
time: each link takes gigabytes, so lower it on a host with little memory.
Every round measures each base and the
current tree back to back, rotating which goes first, for
`BENCH_RUNTIME_ROUNDS` rounds (default 3). The revisions are each other's
control, so there is no unprofiled run per revision. One generator drives them
all: the current tree's, unless `BENCH_GENERATOR` names a revision. Hold it
fixed across a bisect's runs, so client changes (flow control, subscription
options) can't move what an old relay spends per frame.

The run ends with each revision's median and range at each worker count in
`instructions-summary.json`, including the groups the generator confirmed lost
between the reports bracketing each counter window and the host's highest
one-minute load during it. Admission only waits for room when the run starts,
so judge cells by the load they actually ran under.

After seven seconds of warmup, acknowledged perf enable/disable commands bound
five seconds of relay counters. `instructions/instructions.json` records both
acknowledgement brackets, their uncertainty, and the delivered frames linearly
interpolated between the generator's surrounding 500 ms reports at those same
boundaries. This is a sampled delivery estimate, not exact frame accounting.
Missing, uncounted, or multiplexed counters and unbracketed delivery fail the run.
Lost or throttled instruction samples also fail. Inspect the host's sample-rate
limit and buffers before choosing a larger fixed period for the whole comparison;
some sample-rate limits throttle on every interrupt, regardless of the period.
On the profiling host, a 1,000 Hz limit throttled every sample even at a period
of 10,000,019. Temporarily raising `kernel.perf_event_max_sample_rate` to 100,000
allowed complete captures. Save and restore the original setting around the
whole gated run; the driver records the observed limit and changes no sysctls.
The host sampler lasts nineteen seconds, so delivery reports bracket both edges
of the counter window and cover the sampling window after it. The normal
`summary.json` still describes its own final throughput window; use
`instructions.json` for instruction comparisons.

`BENCH_INSTRUCTION_PERIOD` defaults to 1,000,003 retired instructions per
sample. The fixed-period recording covers the five seconds after the counter
window, not the window itself, so sampling interrupts, which run as the relay's
kernel instructions, stay out of the counts. `instructions.folded` weights each
stack by that period; scale stacks to a frame by their share of samples.
`perf.data`, raw `stat.json`, `perf.log`, thread names, CPU sets, and delivery
reports remain with the evidence. Both counters and samples cover only the
relay. The default report skips inline expansion to keep worker sweeps fast.
To expand inline frames later, run this from the repository root with
`cell` set to the workload directory containing `load.jsonl`. Keep the
profiled binary available for symbol lookup. This rewrites the folded stacks
and report and preserves the raw recording.

```bash
nix develop --command python3 bench/instructions.py report "$cell/instructions" "$cell/load.jsonl" --inline
```

Compare equivalent delivery and loss. Instructions reduce frequency noise, but
not batching: a relay contending with other host work handles more frames per
wakeup, so each frame costs fewer instructions. On the profiling host, cells
measured under a one-minute load above about 9 read 5-20% low, so compare
cells from quiet stretches within one run. Pinning does not remove interference
from other host work.

## Heap

The heap mode builds the relay with `moq-relay/jemalloc` (the other modes keep
the default allocator) and starts it with jemalloc profiling active from
startup, accumulating allocations, at one sample per 64 KiB allocated. Once
the relay has installed its SIGUSR1 handler, `rs/moq-tokio/src/jemalloc.rs`
dumps a snapshot on each signal: `before` the load connects, `steady-start` and
`steady-end` around the steady window, and `teardown` once the relay's internal
`/sessions` list is empty after the generator closed its sessions (refused if
that takes over 15 s). `jeprof`, from the dev shell, symbolizes them:

- `heap/heap.json`: retained bytes at each snapshot, and allocation churn
  (bytes and allocations per second) between the two steady snapshots.
- `heap/churn.folded`: what the steady window allocated, by stack.
- `heap/retained.folded`: what the heap held at `steady-end`.
- `heap/teardown.folded`: what the load left behind after teardown, net of
  `before`; a leak candidate when it grows.

All are jemalloc's sampled estimates. A run without resolved MoQ frames in its
churn is refused.

The `idle` workload, for this mode only, reports what each connection costs the
relay before it carries anything:

```bash
nix develop --command just bench-profile heap idle 4
```

It dials 2,000 connections over 10 s that neither publish nor subscribe, then
measures once their count has held for 15 s: RSS is flat within 3 s of the last
connect, and the rest outlasts the relay's 10 s idle timeout. The control and the profiled run
each write `idle.json`; both must find the relay's `/sessions` list holding
exactly as many connections as the generator counts, and divide by that. Each
figure is the growth since a baseline taken before dialing:

- `control-RSS/c`: resident bytes per connection without heap profiling, the
  number to quote. `profiled-RSS/c` adds jemalloc's sampling records.
- `heap/c`: sampled heap per connection, also `heap_bytes_per_connection` in
  `heap.json`. It repeats more closely than RSS, so compare this one first.
- `heap/growth.folded`: that growth by stack, sampled every 4 KiB. Divide a
  stack by `connections` for its bytes per connection.

An idle relay may allocate nothing in the steady window, so this workload needs
resolved MoQ frames in the growth instead of the churn.
