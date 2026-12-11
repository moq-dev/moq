# [S] Decide how far to optimize the CPU-bound exhaustive Rust tests

## Goal

Settle, and then carry out, how the CPU-bound exhaustive tests that still dominate PR-gate test-slot time get faster without shrinking what they explore: `kixel-net` `route::tests::multicast_search::*` (triangle about 4.8 s, shared hop about 1.9 s), `moq-net` `publisher_accounting::parity::*` (about 21 CPU-s over five tests), and `mesh_sweep::*` (about 8 CPU-s).

Non-goals: weakening exhaustive search bounds or moving PR-gate invariants to Nightly.

## Plan

[moq-dev/moq#11304](https://github.com/moq-dev/moq/pull/11304) took the wall-clock waits and the explorers' algorithmic waste: the RTSP integration test (16 s to 1.4 s, its fake camera now sends sender reports), the lingering `import` tests (5.2 s to 0.2 s), the stats-driven `refusals` tests (2.1 s to 0.3 s), the `multicast_search` fingerprint (derived `Hash` instead of formatting the whole simulation with `Debug`, triangle 7.9 s to 4.8 s with identical state counts), and the duplicate debounce run (5 s to 0.04 s). What it measured about the rest:

- Profiles of the triangle search and the parity check put 60-75% of samples in `core`/`alloc` generics (BTreeMap, iterators, `fmt`, SipHash) monomorphized into the in-tree crates at `-O0`, and at most 5% in third-party crates. `[profile.dev.package.kla] opt-level = 3` changed nothing measurable.
- `[profile.dev.package.kixel-net] opt-level = 3` cuts the three slow `kixel-net` tests from 17.0 to 3.7 CPU-s but adds 66 CPU-s to every rebuild of `kixel-net`'s lib test target (9.6 to 76 CPU-s, 6 to 25 s wall), and `opt-level = 1` trades +49 compile CPU-s for -10 test CPU-s. Every gate run that tests `kixel-net` also rebuilds it, so neither is a net win there; `moq-net` is the same trade on a larger crate.
- The remaining `multicast_search` costs are the per-step clone (0.7 s), the routers' own work (1.6 s), and SipHash over the derived `Hash` (1.4 s) of the triangle's 90,807 steps.

## Waiting

- Maintainer: The exhaustive `kixel-net` and `moq-net` explorers spend most of their time in `-O0` std generics, and optimizing those in-tree crates costs more compile than it saves on every gate run that tests them. How should this quest continue?
  - Accept the current cost and delete this quest (Recommended) - the waits and waste are gone, and [swole test caching](/quest/0.22.0/swole-test-rollout.md) skips these tests on every run that leaves their crates unchanged, with no compile-time trade
  - Optimize `kixel-net` (and `moq-net`) in the test profile at `opt-level = 1` - the explorers get about 2x faster, every edit to those crates rebuilds about 6x slower
  - Run the explorers in a separate optimized build in the gate - the tests get about 5x faster, the gate compiles `kixel-net` and `moq-net` a second time

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Prune and consolidate rs/moq-net unit and integration tests](/quest/0.22.0/prune-tests/moq-net.md) - prunes `moq-net` test volume, though not its `kla` proofs
- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - skips unchanged test binaries
- [Let the moq-gst redial tests skip real reconnect backoff](/quest/0.22.0/dev-cpu/gst-redial-backoff.md) - the moq-gst redial tests' real backoff waits
