# [M] One command measures a kuic change against its merge-base

## Goal

On the measurement host, one command takes a kuic head and a base
revision (the head's merge-base with `main` by default), builds both, and
reports what
[the rule](/quest/m3/kuic-perf/README.md) asks a PR to record:
instructions for every counted kuic row, code size, and, when either
moved, cycles and instruction-cache refills per instruction and paired
time per iteration, with the run's own A/A noise over copies of both sides. It prints the table a PR pastes under `## Validation`, and
exits non-zero on a miss. `rs/kuic/AGENTS.md` then names the command where
it names a procedure today, and `bench/README.md` documents it.

## Plan

The epic's README has the decisions, the measured facts about the
measurement host, and the procedure this replaces step for step.
Recommended, for the implementer to confirm:

- **Wrap what exists; add only what is missing.** Instructions are swole's
  `sim` through `sh/rs/instructions.sh`, given a way to select one
  package's targets without a file of row names. The hardware pass is
  swole's `bench` once
  [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) has moved
  kuic's benches to its harness (`just bench <base> -- -p kuic ...`
  already holds the benchmark lock and splits its events into passes the
  CPU can count), and `perf stat` on the bench binaries until then.
  Prototype scripts for the `perf stat` form (`run.sh`, `analyze.py`) are
  on the local branch `proto/quic-ext/notes` in the maintainer's checkout,
  under `proto-notes/iterate1/hw/`.
- **What swole lacks goes to swole.** Three things the rule needs were
  measured to matter and are not known to be in swole's `bench` mode: the
  instruction cache counted with the vendor's refill events where the
  generic miss event is noise, an A/A from several copies of each
  side's binary, and every run pinned to one core of one type on a CPU that mixes
  two. Check each against swole first; what is missing is a quest in
  kixel-ai/swole, with a local fallback here only while it is open.
- **Hardware only when needed.** The exact count and the code size run
  always. The hardware pass runs when either moved, or on request, since
  it needs the quiet host and about ten minutes.
- **It refuses a number it cannot stand behind.** A build that went
  through `mbx` or reused a shared target directory, a multiplexed event, an A/A outside a sane band (a host
  that was not quiet), a base that does not build: each is an error naming
  the cause, never a row in the table.
- **Bounds from the rule, in one place.** No row more than 1% over with
  every opt-in, off-by-default extension unnegotiated; the control rows unmoved
  unless the PR touched their code; cycles and refills per instruction
  inside the A/A, and time per iteration (Criterion's thread-CPU estimate
  from normal runs, never a fixed-duration run's `task-clock`, and the
  paired relay rounds) too.
  A miss prints the functions that moved (a Callgrind diff of the
  symbol builds, `cargo bloat`).
- **Rows a PR adds, and rows only the head can run,** follow the rule in
  the epic's README: bench-only commits applied to the merge-base where it
  can run the workload, otherwise compared at the head.
- **The counted rows exist.** The warmed receive, send, and handshake rows
  landed in [moq-dev/moq#10025](https://github.com/moq-dev/moq/pull/10025).
- **An explicit base.** [The landing count](/quest/m3/kuic-perf/landing.md)
  passes a landing's parent and [the nightly series](/quest/m4/perf/kuic-series.md)
  the previous night's commit; on `main` the merge-base is the head itself.
- **The landing count reuses it.** [The landing quest](/quest/m3/kuic-perf/landing.md)
  runs the same instruction count and bounds against a landing's parent,
  so keep that half callable on its own, without the hardware pass.

Verify it two ways:

- **A known miss.** Run it on
  [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)'s head
  `b2de74da6` against that head's merge-base: it reports rows over the
  bound. Planning counted 51 of 115, the worst 4.0% over, with the warmed
  rows applied to both sides.
- **A known pass.** Run it with the base as its own head: no row moves,
  and the hardware figures sit inside the A/A it measured.

Public API: none. Wire: none.

## Hosts

- linux - Callgrind and `perf_event_open`
