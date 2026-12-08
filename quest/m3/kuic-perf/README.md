# kuic's cost is measured before a change merges

## Goal

Every change to kuic has its instruction cost measured against its merge-base
before it merges, by one rule and one command (`just bench-kuic count`), and a
change that adds instructions is tied to the PR that made it. Hardware
benchmarks (`just bench-kuic compare --hardware`) are planned nightly and run
before releases rather than on every PR. Work on kuic, starting with
[the multipath epic](/quest/m3/quic-multipath/README.md)'s protocol port and
the children after it, then builds on a figure it can trust.

Non-goals: a nightly hardware series on a dedicated host, which is
[its own quest](/quest/m4/perf/kuic-series.md); other crates' benches; the
browser benches.

## Plan

Decided 2026-11-30 (maintainer, at the pick round of
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7283310247)):

- ✅ Measuring kuic's performance when a PR is made is planned apart from
  the multipath plan and above m4: m3, whose named consumer is every kuic
  change, so that work on kuic can build on it with confidence (rejected:
  landing it with that plan as one m4 quest).
- ✅ A rule says how performance is measured before a change merges into
  kuic: what, how, against what baseline, with what noise floor, and what
  the PR records.
- ✅ The nightly hardware series on a dedicated quiet host is its own
  lower-priority quest. Until it exists the maintainer keeps the
  measurement host quiet for PR-time runs.

Decided earlier the same day (maintainer, on
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7281104865)):
✅ counts against each PR's merge-base with `main`, plus hardware-counter
and wall-clock checks on a quiet host (rejected: a frozen baseline commit;
instruction counts alone).

Decided 2026-12-06 (maintainer, /quest-run, on
[moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021#issuecomment-7459624807)):
✅ count every landing that can move kuic on `main` right after it lands,
each against its parent, so a regression names its PR without a bisect;
nothing gates the merge queue, so the 2026-10-20 "benchmarks never gate the
queue" decision stands (rejected: gating the queue on the exact count for
kuic PRs; the rule and the nightly series alone).
[The landing quest](/quest/m3/kuic-perf/landing.md) builds it. This is
newer than [landing counts](/quest/m3/landing-counts/README.md)' 2026-12-01
rejection of a kuic-scoped, post-merge count, and wins for kuic; the
Nightly batch count still covers every other crate, and kuic for any
landing the landing count missed or failed to count.

Decided 2026-12-08 (maintainer, triggered by
[moq-dev/moq#11074](https://github.com/moq-dev/moq/pull/11074)):
✅ drop the per-PR hardware benchmark requirement from `rs/kuic/AGENTS.md`
(superseding the 2026-11-30 PR-time hardware-counter and wall-clock rule
above). PRs run exact Callgrind instruction counts (`just bench-kuic count`,
on any x86-64 Linux host); hardware benchmarks (`just bench-kuic compare
--hardware`) are planned nightly ([kuic hardware series](/quest/m4/perf/kuic-series.md))
and run before releases ([Performance audit](/quest/m3/audit-perf.md) and
`RELEASE.md`), with pre-release runs providing hardware coverage until the
dedicated nightly runner is active (rejected: requiring `just bench-kuic
compare` on `g14` for every change).

**Where the rule lives.** Crate rules live in a nested `AGENTS.md`
(`rs/kio`, `rs/moq-net`, `rs/moq-relay`), and kuic had none: its only rules
were the upstream-port notes in `rs/kuic/README.md` and CONTRIBUTING's
Forks section. `rs/kuic/AGENTS.md` holds the per-PR instruction-count rule
(`just bench-kuic count`), while `just bench-kuic compare` (`bench/README.md`,
kuic) runs the code-size and hardware pass for nightly benchmarks, pre-release
audits, or on-demand investigation.

**Why counts are not enough**, measured planning the multipath route seam
([moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010), Evidence):
a build with a second compiled copy of the connection and 36 helpers forced
inline counted fewer instructions than its base on the receive and send
rows, took 28% to 30% more instruction-cache refills per instruction on
hardware, and moved rows of benches that run no connection code by -23% to
+10%. Callgrind's simulated cache saw a change but swung from +11% to +40%
when one attribute moved.

**What exists, to build on:**

- `sh/rs/instructions.sh compare <base>` counts both sides under Callgrind
  through swole, exactly, from one worktree. The nightly Instructions
  workflow runs the same script and records its counts, but since Kixel
  Quest's filer and bisector retired on 2026-11-30 nothing files or
  bisects them until [the batch count](/quest/m3/landing-counts/batch-count.md)
  lands.
  [Repeatable counts](/quest/m3/repeatable-instruction-counts.md) owns
  determinism.
- [moq-dev/moq#10025](https://github.com/moq-dev/moq/pull/10025) added
  the warmed receive, send, and handshake rows, and made
  `sh/rs/instructions.sh` bypass `mbx` (`MBX_DISABLE=1`).
- [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves every
  bench to swole's harness, after which `just bench <base> -- -p kuic ...`
  times each bench under the benchmark lock and reads the hardware
  counters the host allows. Until it lands, swole's `bench` mode refuses
  kuic's benches and the counters come from `perf stat` on the bench
  binaries.
- `just bench-relay <base> quic` compares the relay workloads over QUIC in
  paired rounds, and [loaded cells](/quest/m4/perf/bench-loaded-cells.md)
  plans the rule for refusing a run another process disturbed.

**The procedure by hand**, which `just bench-kuic` now runs (step 1 in
`count` for every PR; steps 2 to 4 in `compare` for nightly, pre-release, and
on-demand hardware runs), kept for the measurements behind each step. Hold the
benchmark lock (`bench/lock.sh`) for the hardware and wall-clock parts.

1. **Instructions.** With the guards `sh/rs/instructions.sh` sets: no
   `mbx` and no incremental build, a target directory of its own so no
   artifact the shim left is reused, and its `RUSTFLAGS`:

   ```bash
   MBX_DISABLE=1 CARGO_INCREMENTAL=0 VALGRIND_BUG_494162=1 \
   RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
   nix run --inputs-from . swole -- sim "$(git merge-base HEAD origin/main)" -- \
     --locked --target-dir "${CARGO_TARGET_DIR:-target}/instructions" \
     -p kuic --features kuic/fuzz \
     --bench endpoint --bench receive --bench sent_packets --bench streams
   ```

   The script itself counts every package unless `--benchmarks` names
   each row. A row the PR adds is counted on both sides by applying the
   PR's bench-only commits to the merge-base, where the merge-base can run
   the workload; a workload only the head can run is compared at the
   head, on its own budget. One side of the 111 rows on `main` (115 with the four that
   #9897's bench-only commits add) builds in a minute
   and counts in half a minute on the measurement host.
2. **Code size.** Build the benches natively, each side from its own
   worktree into its own target directory and with step 1's `MBX_DISABLE=1`
   and `CARGO_INCREMENTAL=0`, since two trees sharing one can link each
   other's library (`cargo bench --locked -p kuic --features fuzz --no-run
   --target-dir "${CARGO_TARGET_DIR:-target}/kuic-perf-<base|head>"`).
   Compare `.text` of each kuic bench binary (`size`), and of the send and
   receive paths' largest functions (`cargo bloat`), both sides.
3. **Hardware**, when step 1 or 2 moved. Copy step 2's binaries several
   times a side for the A/A, and for each of four rows (the large
   `receive_lease` read, `send_write_counted`'s 16 KiB send,
   `send_write_size/streams_1/bytes_64`, `endpoint_handshake`) run every
   binary as `perf stat -e <events> -- <binary> --bench --profile-time 2
   '<row>'` (without `--bench` Criterion runs each row once, in test mode),
   ten repetitions, rotating which binary goes first.
   `connection_blocked` is not one of them: it rebuilds a connection and up
   to 1024 blocked writers every iteration, which `perf stat` counts with
   the row, so the 64-byte write stands in for the stream calls. The rows
   kept still count what Criterion leaves untimed (the handshake row's
   teardown, `receive_lease`'s client half), so counters compare only as
   ratios between copies of the same row, never as the row's own cost.
   - Pin every run to one core of one type, the same for all, with its SMT
     sibling (`thread_siblings_list` under the CPU's `topology` in sysfs)
     left idle, since the two share the instruction cache and front end
     this pass measures. On the measurement host, `g14` (Ryzen AI 9 HX
     370), CPUs 0 to 3 are Zen 5 and 4 to 11 are Zen 5c with half the L3.
   - No more events a pass than the CPU has counters free: five on `g14`,
     where the NMI watchdog holds the sixth. One more multiplexes them
     all, which `perf stat` shows as a running share under 100%.
   - Time per iteration comes from normal Criterion runs of the same
     binaries and copies, base and head alternating (`<binary> --bench
     '<row>'`, no `--profile-time`), compared on Criterion's estimate of
     thread-CPU time per iteration (the benches measure `ThreadCpu`,
     `benches/common/mod.rs`). Never the `--profile-time` runs'
     `task-clock`: Criterion fills that fixed time with fewer iterations of
     a slower row, so it barely moves. These runs can also time
     `connection_blocked`, since Criterion times only its routine.
   - Events, user space only: `instructions`, `cycles`, `branch-misses`,
     and for the instruction cache `ic_cache_fill_l2` plus
     `ic_cache_fill_sys`. Two copies of one binary agree on those refills
     within 1.4% and differ by up to 13% on `L1-icache-load-misses`.
   - The noise floor is the A/A over copies of both sides. Two copies of
     one binary differed by up to 1.5% in cycles per instruction while
     planning, the same way run after run, while repetitions of either
     agreed within 0.6%, so repetitions alone understate it; on
     [the route seam](https://github.com/moq-dev/moq/pull/10049) they
     differed by up to 9%, and refills by up to 12%, from where the
     binary's pages landed
     ([finding](https://github.com/moq-dev/moq/pull/10021#issuecomment-7297240993)).
     A head copy can land worse than the base copies by placement alone,
     so compare distributions, not one base copy.
   - Report `stalled-cycles-frontend` (8% between copies) and
     `iTLB-load-misses` (a few per hundred million instructions) without
     judging by them.
   The four rows' counter runs took about ten minutes for a base, one
   copy, and a head; each further copy, and the timing runs, add a few
   minutes.
4. **Relay**, whenever step 3 runs: `just bench-relay <merge-base> quic`,
   the relay workloads over QUIC in paired rounds, one-path traffic on both
   sides, within noise. (`just bench` would also time every workspace
   Criterion target, base first.) A relay's
   instruction footprint is many times a bench's, so it is where a larger
   hot path costs time first, with or without more refills.
5. **A miss is attributed.** A Callgrind diff between the two symbol
   builds, or `cargo bloat`, names the functions. One build in the
   measurements above had fewer instructions and fewer refills than its
   base on a row and 5% more cycles per instruction, so a row outside the
   noise is explained before anything is tuned.

What remains is [counting each landing against its parent](/quest/m3/kuic-perf/landing.md). The epic has no work of its own.

## Related

- [QUIC multipath](/quest/m3/quic-multipath/README.md) - the first consumer; its plan points to `rs/kuic/AGENTS.md` and keeps only its multipath-only notes
- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - determinism of the counts the rule relies on
- [Performance audit](/quest/m3/audit-perf.md) - each release's audit, which reads what this records
