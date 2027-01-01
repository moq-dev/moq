# [S] Pilot scoped non-Miri MALLOC_CONF for rattle-rust compilation

## Goal

Measure wall time, peak RSS, and cgroup headroom for building `rattle/moq_host` (post-`#15092`) and all 9 Rattle Rust harnesses on Linux CI runner profiles (`public-linux-arm64` with `CHECK_JOBS=6` and 16 GiB `ubuntu-24.04`), and enable `MALLOC_CONF` in `sh/rattle-rust.sh` strictly for non-Miri `rustc` build steps if peak memory fits safely within runner headroom (otherwise document the measurement and defer fully to [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880)).

Non-goals: applying `MALLOC_CONF` globally or to Miri runs, blocking `0.23.0` [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), or splitting `snek`'s monolithic `mir.rs` emission in `moq` (tracked upstream in [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-import` [#15121](https://github.com/moq-dev/moq/issues/15121)): ✅ run this measurement-gated non-Miri pilot in `0.23.x` paired with upstream [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880) for the root-cause 48 MiB `mir.rs` output across all platforms and `crates.io` (rejected: blind global `MALLOC_CONF`; closing in `moq` without measuring; blocking `0.23` `cutover-rs.md`).

### Critical catches to enforce

1. **Never apply to Miri:** `sh/rattle-rust.sh:117-146` launches all 9 Miri harnesses in parallel (`&`) with `NEXTEST_TEST_THREADS`, and `miri` links `librustc_driver` (jemalloc), so `dirty_decay_ms:-1,thp:always` across concurrent Miri workers risks OOMing 16 GiB `ubuntu-24.04` weekly runners (`.github/workflows/suite-tests.yml:238-240`).
2. **Scope narrowly & respect caller env:** Only set `MALLOC_CONF` for non-Miri `rustc` compilation when unset (never override an explicit caller `MALLOC_CONF`, e.g., `bench/relay.sh:160`), and verify whether `thp:always` inflates RSS under `CHECK_JOBS=6` + `CHECK_PARALLEL_RUST=1` (`.github/workflows/queue-build.yml:45-66`).
3. **Blast radius:** `sh/rattle-rust.sh` is an input to all 9 `rattle_miri_*` tasks (`quest.toml:380-575`), so any edit to `sh/rattle-rust.sh` retriggers all 9 Miri tasks in CI.

### Verification

- Run paired cold and warm `/usr/bin/time -v just rattle-rust` benchmarks with and without scoped `MALLOC_CONF` under cgroup memory caps matching 16 GiB `ubuntu-24.04` and `CHECK_JOBS=6`, recording wall time, peak RSS, and headroom margin.
- If peak RSS fits safely within runner headroom and yields a clear wall-time win, wire the narrowly scoped non-Miri default in `sh/rattle-rust.sh`; otherwise leave `sh/rattle-rust.sh` unchanged, record the measurements, and defer fully to [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880).
- Negative check on `just rattle-rust asan` and `just rattle-rust miri` confirming Miri does not inherit unbounded decay or `thp:always` and explicit caller `MALLOC_CONF` is preserved.
- Run `just ci`.

Public API: none. Wire: none.

## Required

- [Add moq-lite-08, kixel-00, and moq-transport sessions to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-protocols.md) - waits for `#15092` so measurements reflect the expanded 48 MiB `rattle/moq_host` `mir.rs`

## Closes

- [#15121](https://github.com/moq-dev/moq/issues/15121)

## Related

- [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880) - upstream root-cause issue to split or shrink the monolithic 48 MiB `mir.rs` output across all platforms and `crates.io`

## Hosts

- linux - cgroup memory measurements and CI runner profiles (`public-linux-arm64` and `ubuntu-24.04`) are Linux-only
- x86_64
- aarch64
