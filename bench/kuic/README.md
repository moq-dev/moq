# kuic

`rs/kuic/AGENTS.md` asks every PR changing code kuic can run per packet to
count instructions against its merge-base with `main` (`count`, on any x86-64
Linux host swole's `sim` runs on). Hardware benchmarks (`compare`: code size,
perf counters, swole timing, and paired QUIC relay rounds) are not required
per PR. Until a dedicated nightly kuic hardware runner is active,
pre-release runs (`RELEASE.md`) provide kuic's hardware coverage. Pass `--hardware` on nightly and pre-release runs so
hardware sampling is never skipped when counts and `.text` are unchanged; keep
plain `compare` for conditional on-demand investigations:

```bash
nix develop --command just bench-kuic count                                     # per-PR instruction count and bounds
nix develop --command just bench-kuic compare --hardware --base origin/release  # pre-release hardware comparison
nix develop --command just bench-kuic compare --hardware --base <commit>        # planned nightly hardware run
nix develop --command just bench-kuic compare --base <commit>                   # conditional on-demand investigation
```

It prints the Markdown a PR pastes under `## Validation`: both commits, the
host, each row that moved, and the figures below. It exits 1 when a figure is
outside its bound, and 2, with the cause and no table, when it refuses a number.

1. **Instructions**, always: `sh/rs/instructions.sh compare <base> --package
   kuic` counts every row of the `endpoint`, `receive`, `sent_packets`, and
   `streams` targets under SwoleSim, without `mbx`. A row has no bound
   against its base: the table marks each row that rose, for the PR to
   explain (`rs/kuic/AGENTS.md`), and fails none of them. A row of a bench that runs no connection code
   (`schedule/*`, `sent_packets/*`) may not move at all unless the change
   touched the sources it measures or what builds every bench (`Cargo.lock`,
   the root or kuic's `Cargo.toml`, the toolchain, `.cargo/config.toml`,
   `flake.lock`, `flake.nix`, `rs/kio/`, `rs/kongest/`, `rs/moq-crypto/`,
   `rs/workspace-hack/`, or `sh/rs/instructions.sh`). Head commits that touch only `rs/*/benches/` are
   first applied to the base, so rows they add count on both sides; when they
   do not apply or do not build there, those rows show as head only and
   nothing judges them. A `*_negotiated` row counts a connection that
   negotiated multipath at a limit of one path, and a `*_negotiated4` row at a
   limit of four, both on the many-path route with one path open, and a
   `*_negotiated4_backup` row at a limit of four with a second path open as an
   idle backup. They are counted against the merge-base like every other row,
   with no budget against the one-path route, as is any row that negotiates
   an opt-in extension: a rise is marked for the PR to explain, so an
   extension's cost never blocks a one-path win. A second table
   shows each beside the one-path row of its workload at the head, the row
   named without the suffix, for information only.
   `KUIC_BENCH_MAX_PATHS=server:1` (or `client:1`) gives every other row's
   server (or client) a path limit, so a count shows multipath advertised by
   one end costing a connection that stays on the one-path route nothing;
   `1` negotiates it on every row, which `bench/kuic.py` refuses, since no
   one-path row is then left to count.
2. **Code size** (`compare`): each side's benches build natively from a
   worktree of its own into `target/kuic-perf-base` or `target/kuic-perf-head`
   (under `CARGO_TARGET_DIR` if set), symbols kept, and the table compares each
   binary's `.text`.
3. **Hardware** (`compare`), when a count or `.text` moved, or with
   `--hardware`, from a committed head. `compare` holds the benchmark lock from
   its first build. Every run is pinned to one CPU
   (`--cpu`; by default an isolated CPU if the host sets any aside, else the
   last of the fastest core type, never CPU 0), and its SMT siblings get no
   work. It copies each side's binaries `--copies` times (default 3), so the
   kernel places each copy's pages anew. For `receive_lease`'s large read,
   `send_write_counted`, the 64-byte `send_write_size` write, and the plaintext
   handshake's targets (`receive`, `streams`, `endpoint`), it runs every copy
   under `perf stat` `--repetitions` times (default 10), rotating which copy
   goes first. swole's harness runs no single row outside swole
   ([kixel-ai/swole#276](https://github.com/kixel-ai/swole/issues/276)), so each
   run calls every row of its target once after its setup, and its count
   compares only as a ratio between copies. Across the change that added the
   `*_negotiated` rows ([moq-dev/moq#11208](https://github.com/moq-dev/moq/pull/11208)),
   such as a pre-release pass against a release without it, only the head
   runs them, so those ratios compare a different mix of rows there. That yields user-space cycles
   and AMD's instruction-cache refills (`ic_cache_fill_l2` plus
   `ic_cache_fill_sys`) per instruction, with branch misses,
   `stalled-cycles-frontend`, and `iTLB-load-misses` reported but not judged.
   Then `swole bench` times each of those rows and `connection_blocked`
   paired, the counted base against the head, and a row misses only when swole's
   verdict, which flags a change whose 95% interval lies past 2%, is `slower`
   (`faster` and `slower` indicate direction; intervals wholly inside ±2% are
   `unchanged`, intervals crossing ±2% are `inconclusive`, and `unresolved` rows
   with reasons `mixed_window`, `short_per_call_window`, `timer_changed`, or
   `throughput_changed` are reported without failing, rendering `-` for the
   ratio and 95% interval when `timer_changed` omits them). Last, `bench/run.sh <base>` over QUIC runs
   the paired relay rounds, then `bench/run.sh <head>` runs them again
   with the head's commit on both sides as their A/A. A figure's A/A is the
   wider spread between the copies of one side; the head's median over its
   copies may not exceed the base's by more than that. A relay case misses
   when every pair finds it slower in CPU per frame, by more than its A/A's
   widest pair.
4. **Attribution**, on a miss: for each bench with a missed count,
   `sh/rs/instructions.sh inspect` profiles its worst row on both sides and
   lists which of the row's hottest functions moved; stderr has the source
   lines and assembly that did. `nm` lists the functions whose size
   moved.

It refuses rather than reports when a build could reuse another tree's
artifacts (a `RUSTC_WRAPPER`), when either side does not build, when a step it
runs fails, when the CPU
lacks AMD's refill events, or when `perf` multiplexed an event (free a counter:
the NMI watchdog holds one). It also refuses when repetitions of one binary
spread more than 3% (0.6% on a quiet host), or copies of one side more than 15%
(placement alone moved them up to 9% in cycles and 12% in refills). Those mean
the host was not quiet, and it names how busy the pinned CPU's SMT sibling was.
The hardware pass needs a quiet measurement host and takes about 15 minutes,
plus the relay rounds.
