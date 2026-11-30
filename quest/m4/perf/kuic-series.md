# [L] kuic's cost is measured every night, and a regression is traced to its landing

## Goal

Every night, on a host whose hardware counters can be read, kuic's cost per
packet and per handshake is recorded as series: instructions, cycles,
instruction-cache refills, branch misses, code size, thread-CPU time, and a
relay's CPU under one-path and negotiated connections together. A change
past a series' own noise files a regression and is traced to the landing
that caused it without anyone asking. The author of a kuic PR gets the same
measurement against their merge-base from one command.

Boundaries: kuic and the relay over QUIC. The moq-net model, the browser
benches, and the wall-clock trends other crates already have are not this
quest's.

## Plan

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7281104865)):
✅ kuic's performance, cache behaviour included, is measured continually by
a quest of its own, and until it lands the multipath quests use
[an interim baseline](/quest/m3/quic-multipath/README.md) by hand (rejected:
the frozen `e88299b48` baseline; instruction counts alone). It sits in the
perf epic as bench tooling nobody is blocked on.

Why counts alone were rejected, measured planning the route seam: a build
with two compiled copies of the connection and 36 helpers forced inline
counted fewer instructions than its base on the receive and send rows and
took 28% to 30% more instruction-cache refills per instruction on real
hardware. Callgrind's simulated cache saw a change but swung from +11% to
+40% when one attribute moved.

What exists, to build on and not beside:

- **Instructions, nightly.** The Instructions workflow counts kuic's
  `endpoint`, `receive`, `sent_packets`, and `streams` targets under
  Callgrind on a hosted runner and uploads them as `kixel-metrics`; Kixel
  Quest files a regression as a quest in m0 and bisects it by dispatching
  the workflow on each step's commit (`bench/README.md`).
  [Repeatable counts](/quest/m3/repeatable-instruction-counts.md) owns their
  determinism, [the counted rows](/quest/m3/quic-multipath/counted-rows.md)
  add the warmed rows and keep `mbx` out of the build, and
  [Nightly's `benchmarks` input](/quest/m3/nightly-benchmarks-input.md)
  makes a bisect step run only what it names. Nothing here redoes those.
- **Wall clock, nightly.** Nightly's paired comparison times every bench on
  hosted runners and confirms a regression past 10%. That bar is right for
  a shared VM and ten times too coarse for kuic's 1%.
- **A relay, by hand.** `just bench-relay BASE`, and `just bench-profile
  instructions`, which pins the relay and reads instructions and cycles per
  delivered frame.
  [Loaded cells](/quest/m4/perf/bench-loaded-cells.md) makes it refuse a
  figure another process disturbed; use its rule, not a second one.
- **Hardware counters, in the tool.** swole's `bench` mode times each
  benchmark and reads the counters the host allows in passes of five
  events, base and current. It measures only benches on its own harness,
  which [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves
  kuic's to; until then the same events come from `perf stat` on the bench
  binaries.
- **Real crypto.** [Bench coverage](/quest/m4/quic-fuzz-and-bench-coverage.md)
  plans the `rind` AEAD and header-protection benches;
  [the protocol quest](/quest/m3/quic-multipath/core.md) adds a real-TLS
  handshake and seal and open first. The series takes whichever exist.

What this quest adds:

1. **The hardware series.** For each counted kuic row: cycles per
   instruction, instruction-cache refills and branch misses per 1,000
   instructions, and thread-CPU time, with the interim baseline's rules for
   this kind of CPU carried over as the tool's defaults (one core of one
   type, no more events a pass than the CPU has counters free, the vendor's
   refill events where the generic miss event is noise, and a second copy
   of the base binary as the A/A). Each series records its A/A noise beside
   its value, so the bar for a regression is the series' own.
2. **Code size as a series.** `.text` of each kuic bench binary and of the
   send and receive paths' largest functions, next to Nightly's existing
   `size/` series.
3. **A mixed relay cell.** One relay serving one-path and negotiated
   connections at once, CPU and instructions per delivered frame, from the
   workload [paths on Linux](/quest/m3/quic-multipath/paths-linux.md) adds
   to `bench/`. Before that lands the cell runs one-path traffic alone.
4. **One command for a PR.** A recipe that runs the same rows against a
   base and prints one table: instructions, the hardware metrics with their
   noise, code size, and thread-CPU time. It replaces the hand procedure in
   the multipath epic, whose section shrinks to a pointer when this lands.
5. **Detection and bisect.** The hardware run uploads `kixel-metrics` like
   the Instructions workflow does, so Kixel Quest files and bisects its
   regressions the same way; a bisect step for a hardware series runs on
   the same host as the series, one step at a time. A cycles change with no
   change in instructions or refills is checked from a second copy of the
   binary before anything is tuned: two copies of one binary differed by
   1.5% in cycles per instruction on the planning host, and one build moved
   a row 5% with less work than its base. Check with kixel-ai/kixel.quest
   what a series has to carry for its rule to use a per-series noise band.

Recommended, for the implementer to confirm:

- Start from the rows and facts in the multipath epic's baseline and in
  [moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010)'s
  Evidence, which has the A/A figures per event.
- The hardware run takes the host's benchmark lock (`bench/lock.sh`) and
  fails loudly when it could not get a quiet window. It never reports a
  disturbed number as a point.
- Write up in `bench/README.md` what each series means, what its noise is,
  and how to rerun a point.

Public API: none. Wire: none.

## Hosts

- linux - hardware counters come from `perf_event_open`

## Waiting

- Maintainer: The kuic performance series needs a machine whose hardware counters can be read, which GitHub's hosted runners cannot offer, and which is quiet while it measures, since the signal it looks for is about 1%. The maintainer's `desktop` workstation is today's profiling host but is shared with agents, and a shared host's load here has been recorded swinging from 2 to 250 during a bisect. Where should the series run?
  - A dedicated bare-metal runner (Recommended) - every night produces a point and every bisect step a clean one; costs a machine and a self-hosted runner to keep, limited to `main` and bisect branches so no pull request's code runs on it
  - A scheduled job on the `desktop` workstation - no new hardware; a night with no quiet window records nothing, and bisect steps wait for one
  - Hosted runners, instructions only - nothing to buy or keep; no hardware series, which is what the decision to measure cache behaviour ruled out
- Maintainer: Once kuic's cost is measured every night, something has to decide what a kuic pull request must show before it lands. On 2026-10-20 you decided that benchmarks never gate the merge queue, and Nightly's comparison catches drift after the fact. What should a kuic PR have to pass?
  - Nothing in the queue: the author runs the one-command comparison and records it under Validation, and the nightly series catches and bisects what slips (Recommended) - keeps the 2026-10-20 decision; a regression costs one night and an automatic bisect
  - A required instruction-count check on PRs that touch `rs/kuic` - exact and runs on a hosted runner, but reverses that decision for one crate and fails a PR for an inlining shift it did not write
  - A required hardware check on the quiet runner - stops a cache regression before it lands, but every kuic PR waits on one machine and inherits its noise

## Required

- [kuic's receive, send, and handshake paths are counted in steady state](/quest/m3/quic-multipath/counted-rows.md) - the warmed rows, the handshake bench, and a count `mbx` cannot change

## Related

- [QUIC multipath](/quest/m3/quic-multipath/README.md) - the interim baseline this replaces, and the measurements behind its rules
- [Performance audit](/quest/m3/audit-perf.md) - each release's audit reads these series for kuic
- [The instruction bench rejects cells measured on a busy host](/quest/m4/perf/bench-loaded-cells.md) - the rule for refusing a disturbed run
- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - determinism of the counts this adds hardware beside
- [Close kuic fuzzing, real-crypto benchmark, and sim coverage gaps](/quest/m4/quic-fuzz-and-bench-coverage.md) - the real-crypto rows the series takes
