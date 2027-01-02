# [S] Align rattle-rust harness profiles/versions and parallelize non-Miri runs

## Goal

Eliminate avoidable dependency recompilation and serial execution in `sh/rattle-rust.sh` by aligning `klaw` versions and `[profile.dev]` settings across the 9 standalone Rattle Rust harnesses (after measuring what Cargo actually recompiles across its shared `--target-dir`) and running non-Miri harness builds/tests concurrently across host cores within runner RAM ceilings, cutting `just rattle-rust` wall time and CPU cost without allocator-tuning workarounds.

Non-goals: tuning `MALLOC_CONF` around `rustc` (dropped as a workaround in favor of this cleanup and upstream [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880)); altering `test/resume-reader.sh`, `test/route-sweep.sh`, or `test/route-race.sh` (all three already compile with `--release` plus `debug_assertions` and `overflow_checks`); reducing Miri or model-check coverage; adding new CI cache layers.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ drop `rattle-rust-jemalloc-pilot.md` in favor of fixing the real build/scheduling bottlenecks in `sh/rattle-rust.sh` alongside upstream [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880).

### Verified baseline

- `sh/rattle-rust.sh:74-86` already shares `--target-dir "target/rattle${mode:+-$mode}"` across all 9 harnesses (`parity`, `live_cases`, `cache_cases`, `route_cases`, `bridge_cases`, `ietf_cases`, `lite07_cases`, `lite08_cases`, `moq_host`), so identical dep/profile hashes already reuse compiled artifacts.
- The actual avoidable cost is:
  1. **Profile and version drift across manifests**: `rattle/live_cases` pins `klaw = "0.7.0"` while `cache_cases`, `route_cases`, `bridge_cases`, `ietf_cases`, and `lite08_cases` use `klaw = "0.8"`; and `rattle/moq_host` sets `[profile.dev.package."*"] opt-level = 3` (rebuilding `moq-net`/`kio` differently from sibling dev harnesses like `lite07_cases`).
  2. **Serial `for`-loop execution (`sh/rattle-rust.sh:80-86`)**: non-Miri `just rattle-rust` invokes `translated nextest run` and `translated nextest run --release` strictly one harness at a time (`for crate in "${crates[@]}"; do cargo_in "$crate" "$@"; done`), leaving cores idle during single-crate LLVM codegen and test tails (unlike the Miri path at `:125-145`, which already runs harnesses concurrently).

### Physics floor & approach

- **Hardware floor**: Common dependencies across the 9 harnesses should compile once per profile (`debug` / `release`) with zero version/profile drift, and independent harness test binaries should saturate available runner cores instead of idling on serial single-crate link/test tails (complementing upstream [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880) splitting the 48 MiB `mir.rs`).
- **Implementation**:
  1. **Measure first**: Run `just rattle-rust` from a clean `target/rattle` directory with `cargo --timings` / per-crate timing logs to record exact duplicate dependency compilations and serial idle time across all 9 harnesses.
  2. **Align versions and profiles**: Upgrade `rattle/live_cases` off `klaw = "0.7.0"` to match sibling harnesses (`0.8`) and reconcile dev profile overrides (`moq_host` vs sibling harnesses) where doing so cuts total compile+run wall time without slowing any harness's tests; keep `quest.toml` `[land.generated]` and `sh/rs/standalone-locks.py` passing.
  3. **Parallelize non-Miri execution safely**: Run independent harness builds/tests concurrently (or unify manifests under one workspace only if measurements show shared-target lock contention dominates), keeping peak RSS safely within 16 GiB CI runner headroom and leaving Miri's concurrency budget unchanged.
  4. **Verify**: Report paired before/after cold and warm wall time, CPU-seconds, and peak RSS for `just rattle-rust`, plus `CHECK_MODULES=rattle_miri just ci` and `just ci`.

Public API: none. Wire: none.

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - benefits from faster `rattle-rust` wall time before sharding
- [Parallelize TS validation and fix slow Windows/macOS Rust tests](/quest/0.22.0/ci-parallel-ts-and-platform-test-speed.md) - sibling CI suite root-cause quest
- [kixel-ai/snek#880](https://github.com/kixel-ai/snek/issues/880) - upstream root-cause issue to split/shrink the monolithic 48 MiB `mir.rs` output
- [#15121](https://github.com/moq-dev/moq/issues/15121) - superseded jemalloc `MALLOC_CONF` workaround issue
