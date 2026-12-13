# [M] kuic's hardware cost is a nightly series on a dedicated quiet host

## Goal

Every night, on a host kept for it whose hardware counters can be read,
kuic's cost per packet and per handshake is recorded as series beside the
instruction counts Nightly already keeps: cycles and instruction-cache
refills per instruction, branch misses, thread-CPU time, code size, and a
relay's CPU under one-path and negotiated connections together. A change
past a series' own noise files a regression, and its bisect runs on the
same host.

This is the hardware-benchmark half of measuring kuic, paired with pre-release
hardware comparisons ([Performance audit](/quest/0.22.x/audit-perf.md) and
`RELEASE.md`). Per-PR instruction counts stay in
[its own epic](/quest/m3/kuic-perf/README.md).

## Plan

Decided 2026-11-30 (maintainer, at the pick round of
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7283310247)):
✅ the nightly hardware series runs on a dedicated quiet host and is its own
quest, below the PR-time measurement in priority (rejected: one quest for
both, landed with the multipath plan). The two alternatives that plan had
offered beside a dedicated host, a scheduled job on the shared `desktop`
workstation and hosted runners with instructions only, were not taken. It
sits in the perf epic as bench tooling nobody is blocked on.

Decided 2026-12-08 (maintainer, triggered by
[moq-dev/moq#11074](https://github.com/moq-dev/moq/pull/11074)):
✅ hardware benchmarks are no longer required per PR; run them nightly (this
quest, once its dedicated runner is active) and before releases
([Performance audit](/quest/0.22.x/audit-perf.md) and `RELEASE.md`) instead
(superseding the 2026-11-30 PR-time hardware rule in
[kuic-perf](/quest/m3/kuic-perf/README.md)). Until the dedicated nightly runner
exists, pre-release runs on the quiet measurement host provide kuic's hardware
coverage. This quest stays in `m4` (blocked on the host wait below) and blocks
nothing.

What exists, to build on and not beside:

- **The command.** `just bench-kuic compare --hardware` (`bench/README.md`, kuic) measures a
  kuic branch against a base with the instruction and hardware bounds and this kind of
  CPU's quirks built in (one core of one type, no more events a pass than
  counters free, the vendor's refill events, several copies of each side's
  binary as the A/A). The series runs that command against the previous
  night's commit and keeps what it prints. It adds no second way to
  measure.
- **Instructions, per landing and per batch.**
  [kuic's landing count](/quest/m3/kuic-perf/landing.md) counts each
  landing that can move kuic against its parent, and
  [the batch count](/quest/m3/landing-counts/batch-count.md) counts every
  other crate's range, and kuic for landings the landing count missed, and
  bisects it.
  [Repeatable counts](/quest/0.22.0/repeatable-instruction-counts.md) owns
  their determinism. Nothing here redoes those.
- **Wall clock, nightly.** Nightly's paired comparison times every bench
  on hosted runners and confirms a regression past 10%: right for a
  shared VM, far too coarse for the fractions of a percent kuic's
  exact counts resolve.
- **A relay, by hand.** `just bench-relay BASE` and `just bench-profile
  instructions`. [Loaded cells](/quest/m4/perf/bench-loaded-cells.md)
  makes the latter refuse a figure another process disturbed; use its
  rule, not a second one.
- **Real crypto.** Bench coverage (finished in
  [moq-dev/moq#10869](https://github.com/moq-dev/moq/pull/10869)) added the
  `rind` AEAD and header-protection benches, and the `endpoint_tls/*` rows
  ([moq-dev/moq#10445](https://github.com/moq-dev/moq/pull/10445)) added a
  real-TLS handshake and seal and open. The series takes
  whichever exist.

What this quest adds:

1. **The hardware series.** For each counted kuic row: cycles per
   instruction, instruction-cache refills and branch misses per 1,000
   instructions, and thread-CPU time, each with the A/A noise the run
   measured, so a series' bar for a regression is its own.
2. **Code size as a series.** `.text` of each kuic bench binary and of the
   send and receive paths' largest functions, next to Nightly's existing
   `size/` series.
3. **A mixed relay cell.** One relay serving one-path and negotiated
   connections at once, CPU and instructions per delivered frame, from the
   workload the multipath epic's paths-on-Linux quest adds to `bench/`.
   Before that lands the cell runs one-path traffic alone.
4. **Detection and bisect.** Kixel Quest's filer and bisector were
   retired ([kixel-ai/kixel.quest#312](https://github.com/kixel-ai/kixel.quest/pull/312)),
   so the run judges its own night: a row outside its A/A fails the run,
   which bisects the night's range on this host, one step at a time, and
   reports the culprit PR. The series is signal, not a release check, so
   a red run files in m3 as a signal-only suite does
   ([questline](/quest/README.md)), never in m0. It still uploads
   `kixel-metrics` as evidence. A cycles change with no change in instructions or refills
   is checked against more copies of each binary before anything is
   tuned.

Recommended, for the implementer to confirm:

- The runner takes jobs from `main` and from bisect branches only, so no
  pull request's code runs on it.
- A run that could not measure cleanly fails loudly and records no point.
- Write up in `bench/README.md` what each series means, what its noise is,
  and how to rerun a point.

Public API: none. Wire: none.

## Hosts

- linux - hardware counters come from `perf_event_open`

## Waiting

- Maintainer (action): provide the dedicated host: a bare-metal Linux machine nothing else runs on, with `kernel.perf_event_paranoid` at 2 or lower and an AMD Zen CPU with at least five free hardware counters (matching `bench/kuic.py`'s `ic_cache_fill_l2`/`ic_cache_fill_sys` events, unless `bench/kuic.py` is first widened to pick refill events by CPU vendor), registered as a self-hosted runner under a label of its own. An agent cannot buy or rack a machine, and a shared one was ruled out. Done when `gh api repos/moq-dev/moq/actions/runners` lists the runner online under that label.

## Related

- [kuic's cost is measured before a change merges](/quest/m3/kuic-perf/README.md) - the per-PR instruction-count rule and epic
- [Performance audit](/quest/0.22.x/audit-perf.md) - each release's audit, which runs pre-release hardware comparisons and reads these series once active
- [The instruction bench rejects cells measured on a busy host](/quest/m4/perf/bench-loaded-cells.md) - the rule for refusing a disturbed run
- [Every counted bench repeats its instruction count](/quest/0.22.0/repeatable-instruction-counts.md) - determinism of the counts this adds hardware beside
