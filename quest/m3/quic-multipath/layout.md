# [L] A one-path connection's hot code sits together again

## Goal

A kuic connection that did not negotiate multipath spends no more cycles
per packet received and per handshake than it did before the many-path
route landed ([moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)),
in the binaries this repo ships. That PR brought the one-path route's
instructions to or under its merge-base on every counted row, but the
second compiled copy of the connection moved where the one-path route's
code sits. On `g14` (CPU 2, Zen 5; three byte-identical copies of each
side, 10 runs each), `receive_lease_counted/read/streams_16/packets_16`
read 5.2% more cycles per 1,000 instructions, about 2.3% more per run, and
`endpoint_handshake/plaintext` 4.6% more, with copies within 1.6% and
0.2%. On receive that came with 17% more branch misses and 27% more
front-end stalls per 1,000 instructions, and no more instruction-cache
refills or data-cache misses.

Done when those rows, and the relay over QUIC (`just bench-relay
<base> quic`), read within the A/A noise of PR 9897's merge-base
(`398f46f3c`) built the same way, and the relay's release builds keep the
layout with no hand step. The protocol, the routes, and their instruction counts
are not this quest's: nothing here changes what the code does.

## Plan

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7310555806)):
✅ PR 9897 lands with its one-path pass as it stands, and this quest takes
the cycles left, with a linker symbol order or PGO that keeps `One`'s hot
code together (rejected: holding the PR for a layout pass).

Recommended, open to review:

- Attribute before choosing, by the
  [epic's](/quest/m3/quic-multipath/README.md) hardware method against an
  A/A copy of each side: `perf record` on the stripped binaries under
  `setarch -R`, linked with a map (`-Wl,-Map`), with branch misses and
  front-end stalls bucketed by input section. That says whether the
  one-path route's hot functions now span more pages and cache lines, or
  whether branch prediction moved with their addresses, which decides how
  much a function order alone can recover.
- One recipe builds a binary with the layout, and both the release builds
  and the measurement use it, so the bench rows show what ships.
  `[profile.release]` is fat LTO with one codegen unit, so the layout is
  set at each binary's final link. The relay's builds come first
  (`release-binary.yml`, Docker, the Nix package), since the relay carries
  most connections; moq-ffi's library, which every SDK but Rust's and JS's
  loads, can follow on the same recipe. Crates on crates.io get no layout
  from this; their users link their own.
- Either mechanism names functions by mangled symbol, whose hash moves with
  each toolchain or dependency bump, so a stale order or profile fails a
  check instead of silently stopping working.
- The counted Callgrind series stays on the plain build. A layout that
  changes the instructions a binary runs, as PGO's inlining does, reports
  them beside the hardware rows.

## Hosts

- linux - reads hardware counters through `perf_event_open`, and the relay's release binaries are Linux's first

## Waiting

- Maintainer: How should the binaries this repo ships keep the one-path route's hot code together? Since PR 9897, kuic compiles the connection twice, `Conn<One>` for a connection that did not negotiate multipath and `Conn<Many>` for one that did, and on `g14` the one-path receive row reads about 2.3% more cycles per run and the handshake 4.6% more than before, with more branch misses and front-end stalls but no more instruction-cache refills: where the code sits, not what it runs.
  - PGO, profiled at build time from a fixed workload (Recommended) - LLVM orders functions from the profile's call graph and also lays out each function's blocks for the branches the workload took, which is where the branch misses and stalls point; a code change drops only the changed functions' profile, and each release build pays an instrumented build and a workload run
  - A linker symbol order (`--symbol-ordering-file`) - places the one-path route's hot functions together and changes nothing else, with no training run; it lists mangled names, so it needs a recipe that regenerates it from a profile and a check that fails when it goes stale, and it moves only whole functions, leaving the branches inside them where they are

## Related

- [A connection that negotiated multipath costs less on one path](/quest/m4/quic-multipath-cost.md) - the many-path route's own instructions, which a layout can also place apart from the one-path route's
- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - rewrites both routes' send and receive loops, which moves this layout again
