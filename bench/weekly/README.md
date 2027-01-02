# Weekly trends

The [Headline Scorecard](https://git.moq.dev/bench/) selects fixed workloads
from this history. [headline.json](https://git.moq.dev/bench/headline.json)
keys each measurement by the report name without the workflow artifact prefix,
such as `size/js/watch/gzip`. Each entry gives the full history `series`, original
`value` and `unit`, measured `commit`, and `stale` flag. The UTC date
(`commit_recorded`) is shared by all results for that commit, including
earlier imports. A key appears only for a selected workload measured at its
source's newest recorded commit. The [benchmark guide](../../doc/benchmarks.md)
also covers manual runs, which stay out of the scorecard.

Below it, each weekly series shows the newest value, its baseline, the change, and a
sparkline of the last 30 points. The baseline is the median of the
previous 7 points. A change beyond both 10% of the baseline and 3 times those
points' median absolute deviation is flagged, so each series' own noise sets its
bar: red is worse and green is better, by the series' direction (time, CPU,
instructions, size, and ratios lower; throughput higher). Flagged rows open at the top, worst
first; everything else sits in a collapsed section per source, behind a text
filter. A series with fewer than 8 points is grey.

A failed or cancelled source records no point, so its section is grey and
marked stale with the date and commit of its last measurement; it is never
flagged as a new result. A series missing from its source's newest run was
retired and leaves the table. Re-runs of the same commit collapse to the latest
point.

The Weekly workflow keeps history in the public `pages-moq-dev` Backblaze B2
bucket (`sh/gh/pages-bucket.sh`) as `bench/history.json`: each recorded commit
once, by ID, and each series' values across the commits it spans. The publisher
runs only on `main`, serializes history writes, renders the table from that
history even when every source failed, and deploys the site explicitly by the
uploaded artifact's ID, so re-running its job in place deploys that attempt's upload.

The table includes these measurements:

- The benchmarks of each Rust bench target the instruction counts leave out, timed by swole: the median wall-clock
  nanoseconds per call at this commit (a self-timed benchmark's is the
  duration it returns), named `rust/<label>/<benchmark>`, such
  as `rust/net/rs/moq-net/benches/<target>.rs::<module>::<function>[<argument>]`. The label is
  the group's swole run, so a workspace of its own (`qmux`, `auth`) stays
  apart. A label that times no benchmark at this commit fails its group. The
  paired comparison below assesses a change.
- The CSV tables the JS benchmarks and the Rust benchmark tests print. A header
  line names the columns; the time columns (`ns`, `us`, `ms`, and their
  per-operation variants such as `ns_per_frame` or `plain_ns_per_read`),
  `size_bytes`, `peak_bytes`, `wire_bytes`, `retained_bytes`, `announce_streams`, `mib_per_s`, and `*_packets` and `*_messages`
  columns are measurements, and every other column is a workload dimension in each series
  name, so print outcomes only in measured columns. The Rust benchmark tests
  (`just gh nightly rust-test` and `rust-test-apps`) run in release builds, one at a time, under
  nextest's `bench` profile, which keeps each test's output in a JUnit report;
  their series are named by package and test path, such as
  `rust-test/kongest/gcc/bench/benchmark_per_packet`. A test with no runnable
  path prints only `# benchmark skipped: REASON`; the report omits that capability
  skip while rejecting an empty table or missing measurements.
- Shipping sizes, in bytes: the release artifacts and JS
  bundles the [size report](../../sh/size/README.md) measures, imported from the latest completed measurement
  at its original commit, even when its growth check fails. Release build times stay out.
- Video quality, from the [video-quality harness](../../test/video-quality/README.md):
  each row's mean and minimum VMAF (unit `vmaf`, higher is better) and its worst
  GoP pop ratio (`x`, lower is better), recorded even when a budget breach fails the job.

Hosted runners vary across weeks, so a trend flag prompts a [paired
comparison](#paired-comparison) rather than proving a regression.
Malformed, empty, nonfinite, or duplicate measurements fail validation. The
weekly artifacts retain the reports, raw JS output, nextest JUnit reports, and
each swole run's `--report` JSON, with every measure it took (CPU time, page
faults, context switches, and the perf counters the runner allows), for 45 days. Relay load, audio
quality, and the binding runners ([unmeasured smoke checks](../bindings/README.md)) do not enter the
table.

Render the table from the published history:

```bash
mkdir -p .tmp/pages
bucket=https://f005.backblazeb2.com/file/pages-moq-dev
curl -fsSo .tmp/pages/history.json "$bucket/bench/history.json"
curl -fsSo .tmp/pages/paired.json "$bucket/site/bench/paired.json"
nix develop --command just gh benchmark-report index .tmp/pages/history.json .tmp/pages/bench --paired .tmp/pages/paired.json
```

Then open `.tmp/pages/bench/index.html`. Without `--commit`, the newest
recorded commit counts as current. Reproduce the measurements locally:

```bash
nix develop --command just gh nightly rust-bench
nix develop --command just gh nightly js
```

These write `target/bench/nightly/{rust-bench,js}/report.json`, and each Rust
label's swole report under `swole/`. For a focused Rust run through the same
report:

```bash
mkdir -p .tmp/prefixes/swole
nix develop --command just bench --report .tmp/prefixes/swole/prefixes.json -- -p moq-net --bench prefixes
nix develop --command just gh benchmark-report rust .tmp/prefixes .tmp/prefixes/report.json
```

A new source uploads a `bench-*` artifact containing `report.json`, a nonempty
JSON array of `{ "name": "case/dimensions", "unit": "ns", "value": 123 }`,
and `outcome.json` containing `{ "status": "success" }`. Names must be unique
within a source; dimensions belong in the name. Supported units are `ns`, `us`,
`µs`, `ms`, `s`, `ms/MB`, `x`, `bytes`, `B`, `MiB`, `packets`, `messages`, `streams`,
`instructions`, `MB/s`, `MiB/s`, `B/s`, `ops/s`, `frames/s`, `frames`, and `vmaf`. Optional `range` and `extra` fields retain uncertainty
and context. Validate and combine sources into one night's `report.json` with
`just gh benchmark-report prepare INPUT_DIRECTORY OUTPUT_DIRECTORY`; extending
the table requires no new renderer or history file. A source's `paired.json`, as
`just gh benchmark-report rust` writes for a paired run, joins the paired comparison.

## Paired comparison

Scheduled Weekly runs time each group's commit alone. A dispatched run's
`bench-base` input instead pairs the Rust bench groups (`rust-bench`, `rust-session`, `rust-track`,
`rust-shared`, `rust-relay`, `rust-gateways`, `rust-extra`, `rust-standalone` and `rust-uring`;
[`rust-relay-burst`](../rust/README.md#reconnect-burst) and `rust-relay-sim` would not fit the hour twice)
with that revision on the same runner, so runner variance drops out. It must be in
`main`'s history (the job refuses any other, since it holds an OIDC token); the
run's own commit on `main` gives an A/A run. swole builds the base in its own worktree, then times each
benchmark both sides have in two processes alive together, alternating which
side samples first in each pair. A change is the median of the pairs' ratios
(head/base) with a 95% interval from the order statistics around it. A
benchmark whose whole interval is more than 10% slower is a regression and
fails its job after the upload, so the Alert workflow reports the failed Weekly run;
one whose whole interval is more than 10% faster is listed as faster. Only
`regression` (`slower` in swole) and `faster` indicate direction: an interval
wholly inside ±10% is `unchanged`, and an interval crossing ±10% is listed
separately as `inconclusive` (distinct from `unchanged`, and never failing the
gate). When the two sides cannot be compared fairly, swole withholds a
directional verdict as `unresolved` with a reason: `mixed_window` (one side
timed per sample and the other per call), `short_per_call_window` (per-call
timing where `clock_resolution_ns / 0.02` or `clock_overhead_ns / 0.10` reaches
either side's median), `timer_changed` (one side switched between wall time and
`self_timed`, emitting no ratio or 95% interval), or `throughput_changed` (both
sides declared different work per call, keeping diagnostic ratio/interval
bounds). Unresolved rows are reported for visibility and never fail the gate. A benchmark only one side has is reported as new or
removed, as is every benchmark of a base target from before swole's harness
written with Criterion, which swole times as none. A base target that runs
neither harness, such as one with a plain `main`, fails its pair. When a pair
fails, as when the base cannot build or run, its head is timed alone: the run
keeps its trend points, the comparison lists those benchmarks as unpaired, and
the gate fails the job after the upload. A head that fails alone too fails the
job without a report.

Pairing cancels load common to both samples of a pair, but not load that slows
one side more, which a hosted runner's neighbors can; the 10% bar leaves room
for that until A/A runs on the hosted runner measure how far it reaches.

The table page shows a paired run's comparison above the trend until the next run: regressions,
faster benchmarks, those measured on one side only, and the rest.
`bench/paired.json` on the site holds every benchmark.

Pair a group locally against any revision:

```bash
nix develop --command env BENCH_BASE=origin/main just gh nightly rust-bench
nix develop --command just gh benchmark-report gate target/bench/nightly/rust-bench
```

swole keeps the base's worktree and its build under `~/.cache/swole` for the
next run; delete the directory, then `git worktree prune`, to reclaim them.

## Instruction counts

The Instructions workflow counts each deterministic bench's instructions every
night on `main`, on a hosted runner, under SwoleSim, the simulator in
[swole](https://github.com/kixel-ai/swole). Each
benchmark runs alone in its own SwoleSim process and counts once, so a change of
a few percent shows without pairing. SwoleSim pins each counted process's randomness,
clock, and addresses, so the same code counts the
same at any `--jobs`, host load, or checkout path. Beside
each count, swole writes its estimated cycles, which weigh SwoleSim's simulated
cache misses and branch mispredicts. A count sees no syscall's kernel work, and
holds whatever another thread ran beside the call, which swole counts five
times to take the median, so `sh/rs/instructions.sh` selects only
single-threaded targets without real I/O, and Weekly times only the rest.
Nothing gates on it.

Instruction builds bypass the `mbx` Cargo shim, including both sides of a
comparison and in the nightly workflow. They build into `target/instructions`
(under `CARGO_TARGET_DIR` if set) to keep earlier shim-built objects out. The
shim's learned incremental builds could change a count by up to 0.7% after a
comment-only edit. Existing nightly instruction series rebaseline at the switch
to plain Cargo, so a one-time shift at that commit can come from the build
change alone.

The workflow caches the third-party crates of that directory, which Cargo
reuses only when it would compile the same thing. The first full count on
`main` of each ISO week, or on a new C or Rust toolchain (`just rs instructions
toolchain`), builds them all and saves them, after `just rs instructions trim`
drops the workspace's own crates and binaries. Every later run, bisects
included, reads that cache and rebuilds only what the lockfile moved since.

kuic's counted receive and send rows batch operations on warmed connections.
The endpoint handshake row starts 64 fresh client/server pairs with plaintext
crypto, with pair teardown outside the count. The `endpoint_tls` rows are the
only ones on real TLS, the process's rustls provider: 16 handshakes, and 1 MiB
of full 1-RTT packets on a connection warmed past its first key update.
`just bench-kuic count` compares the full counted `endpoint`, `receive`,
`sent_packets`, and `streams` targets, including `connection_blocked` and
`send_write_grouped`'s window writes on a send-grouped stream, against the PR's
merge-base with `main` (see [kuic](../kuic/README.md)).

Each count's measure names the environment it ran in, such as `instructions
(x86_64-9d154cd7ab99)` and `estimated cycles (x86_64-9d154cd7ab99)`: SwoleSim's
version and guest CPU (the host's, less the features it hides), glibc's tunables,
the libc the benches link, from moq's dev shell, and the cache and branch
simulation with its cycle model. Counts compare only within one fingerprint, and a
bump that moves any of them starts new series, as the switch from Valgrind to
SwoleSim did. A matching fingerprint reproduces CI's counts exactly. On x86-64 Linux:

```bash
nix develop --command just rs instructions fingerprint
nix develop --command just rs instructions run --out metrics.json
nix develop --command just rs instructions compare origin/main  # a table of each bench's change
nix develop --command just rs instructions inspect <benchmark> origin/main  # the functions and lines that moved it
```

Add `--benchmarks <file>`, one name a line, to count only those benchmarks and
build only the bench targets of their names, plus any target of the same name in
another listed package, since Cargo's `--bench` takes no package. A name the
commit lacks fails the run; `run` with `--allow-missing` counts the rest and
names the missing ones on stderr and in a GitHub Actions job summary, failing
only when the commit has none of them. `compare` counts the base and the working tree from one
worktree under `~/.cache/swole`, so a path the build compiles in moves
neither side, and selects each side's packages and targets from what that side
has, so a package or target only one side has reads as added or removed. It
keeps the worktree and its build for the next compare; delete the directory, then `git worktree prune`, to reclaim
them.

## Kixel Quest

The Instructions and Weekly workflows post what they measured to
[Kixel Quest](https://kixel.quest) with `quest ci post` (`just gh ci-post`), which
turns a regression into an investigation quest in `quest/0/`. It bisects one to the landing that caused it by dispatching the
Instructions workflow on a `kixel-bisect/<run>/<commit>` branch, with its
`benchmarks` input naming the suspects, so each step builds and counts only
those. A step at a commit lacking some suspects counts the rest
(`--allow-missing`), and Kixel Quest reads the missing ones as skipped there,
not clean. The Instructions workflow posts swole's `metrics.json`, which
swole checks against Kixel Quest's limits as it writes it; Weekly reports
every successful source's report, without its `bench-*` prefix (`just gh
benchmark-report nightly-metrics`). Only samples measured at the run's own commit
are posted, so a paired comparison's base is left out. A benchmark CSV column becomes a measure of
its row. Kixel Quest reads at most 8 MiB of each metrics file, and a full Weekly run
writes about 0.87 MiB, so the step fails rather than post more.
