# [M] Cut target/debug/deps test binary bloat and stale executable accumulation

## Goal

Shrink `target/debug` size and link time per worktree (currently 10-20 GiB per worktree and 132.0 GiB, or 53.3% of all build disk usage, across 23 worktrees) by consolidating fragmented integration test binaries, auditing heavyweight feature unification and symbol-table bloat in dev/test builds, and fixing or diagnosing why stale hashed test executables accumulate despite `mbx`'s `target.max_executable_builds = 1`.

Non-goals: dropping test coverage, disabling panic backtraces (file and line numbers), or breaking `cargo nextest` filters used by CI and `rs/justfile`.

## Plan

Measured in `t3-15089494/target/debug/deps` (18 GiB total in one worktree, 2026-12-28 resource audit):

- **146 executables account for 11.85 GiB** (66% of `deps/`), alongside 666 `.rlib` files (4.06 GiB) and 1,351 `.rmeta` files (1.94 GiB).
- Multiple hashed copies of the same targets accumulate across edits and feature sets: 3x `moq-*` (`moq-cli`) at **362-366 MiB each** (1.1 GiB), 3x `moq-*` (`libmoq`) at 157 MiB each, 3x `moq_webrtc-*` at 197 MiB, 4x `moq_mux-*` at ~190 MiB, 3x `moq_ffi-*` at 187 MiB, 3x `moq_srt-*` at 182 MiB, and 5x `libmoq_net-*.rlib` at 157-176 MiB (850 MiB).
- `readelf -SW` on `moq-0d33c869310db4e5` (365 MiB) shows **136.8 MiB `.strtab` + 43.0 MiB `.symtab` = 179.8 MiB (49%)** in unstripped symbol tables plus **129.4 MiB `.text`** and 25.2 MiB `.eh_frame`, even with `[profile.dev] debug = "line-tables-only"` (`Cargo.toml:251-258`).
- `cargo metadata` shows **48 separate `[[test]]` integration test binaries** across 20 crates (`moq-mux` 6, `moq-shaper` 4, `moq-net` 4, `moq-gst` 3, `kio-macros` 3, `kio` 3, and 2 each in `qmux`, `moq-video`, `moq-uring`, `moq-relay`, `moq-net-tests`, `kongest`, `kixel-net`), each statically linking its crate graph and repeating link CPU, RAM, and 100-365 MiB disk writes.

### Settled design

1. **Consolidate multi-file integration tests per crate**: merge compatible `rs/<crate>/tests/*.rs` targets into a single `rs/<crate>/tests/integration/main.rs` (one binary per distinct `required-features` / global-allocator / `harness = false` requirement, keeping special targets like `canonical_charge`, `allocations`, `waiter_allocs`, `send` separate where required). Update every nextest `-E` or `--test <name>` filter across `rs/justfile`, `rs/manual.just` (for example `--test exclude_self` and `--test ts`), `.config/nextest.toml`, `sh/rs/`, `sh/gh/nightly.sh`, `test/`, and crate READMEs, including adding the new module prefix to anchored `test(/^.../)` filters so every suite runs identically.
2. **Audit dev/test binary footprint, symbol tables, and feature unification**:
   - Check `sh/rs/test-features.txt` and `rs/workspace-features/Cargo.toml` to confirm whether heavyweight optional stacks (such as `moq-cli/play` pulling `wgpu` + `winit` into `moq-cli`'s 365 MiB test binary, and `wgpu` in `workspace-features`) need to be linked into every `moq-cli` / FFI test binary, or if `play` tests can stay isolated in `just rs play` without hurting `mbx` cache sharing.
   - Directly target the measured 179.8 MiB `.symtab` + `.strtab` (49% of `moq` test binary) and `.rlib` footprint: benchmark symbol-table reduction options (such as `-C symbol-mangling-version=v0`, linker `--gc-sections`/symbol visibility, or stripping non-backtrace symbols if compatible with `line-tables-only`) alongside `[profile.dev.package."*"] debug = false` / `split-debuginfo = "unpacked"` (noting the latter mainly shrink `.rlib`s and the ~31 MiB debug sections rather than `.symtab`/`.strtab`), adopting only settings that preserve workspace `file:line` panic backtraces and do not regress `mbx` hit rates.
3. **Diagnose stale executable retention in worktrees**: determine why `target/debug/deps` retains 3-5 old hashed copies of 150-365 MiB binaries despite host `mbx` `target.max_executable_builds = 1` and `target.prune_outdated_dependencies = true` (check whether `/scratch/t3/worktrees/moq/*/target` bypasses `mbx` managed targets or leaves stale binaries across `clippy-driver` vs plain `rustc` invocations). Fix any repo-side cause (for example mismatched `RUSTC_WORKSPACE_WRAPPER` / feature flags causing duplicate hashes), and file a concrete upstream issue on `mbx` if the pruning gap is in `mbx` itself.

### Verification

- Report before/after counts of integration test targets, total `target/debug/deps` size after `just ci` on a warm worktree, single `moq` test binary size, and panic backtrace output (confirming workspace `file:line` frames stay intact).
- Verify all nextest filters in `.config/nextest.toml`, `rs/justfile`, `sh/rs/select.sh`, and `sh/gh/test-inventory.py` remain valid.
- Run `just ci`.

Public API: none. Wire: none.

## Related

- [Reclaim per-worktree build bloat across target dirs, FFI copies, and clean](/quest/0.22.0/worktree-disk-and-clean.md) - covers secondary `target/*` directories and FFI copies
- [Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts](/quest/0.24/prune-ffi-binding-tests.md) - reduces redundant test code in `moq-ffi` and bindings
