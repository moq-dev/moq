# [M] Adopt swole's fast linker, test runner, and polyglot diff-scoped checks

## Goal

Adopt the generic fast dev-loop capabilities from `kixel-ai/swole` in `moq`: enable `mold` (Linux) / `rust-lld` fast linking without breaking `swole`'s `rustflags` guard, replace `cargo nextest` + `.config/nextest.toml` with `swole test` (sharded parallel runner with cross-host `mbx-cache` test caching and `--no-clippy` local opt-out), and retire `sh/dispatch.sh`'s 905-line hand-rolled diff-routing, full-repo `markdown`/`shell`/`biome`/`justfile` scans, and whole-tree `memo` snapshots while preserving stacked-PR base resolution.

Non-goals: duplicating generic Rust runner, linker, or polyglot diff-scoped lint machinery inside `moq`; changing merge-queue policy (the queue keeps its existing gate semantics while benefiting from faster local and test execution).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- ✅ Grow `kixel-ai/swole` into the shared fast runner across `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` (fast-linker `mold`/`lld` support alongside `RUSTFLAGS`, `swole test`, diff-scoped polyglot repo lints over `mbx-cache`, and incremental Bun/TS checks), then adopt it here rather than maintaining custom orchestration in `moq` (rejected: splitting between `swole` and `quest`; creating a new shared repo; keeping `swole` Rust-only and fixing `sh/dispatch.sh` only inside `moq`).

What this quest wires into `moq` once `kixel-ai/swole` ships those capabilities (land in clean incremental PRs if `swole` ships them in stages):

1. **Fast linker (`mold` / `lld`)**: Add `mold` (Linux) to `flake.nix` and wire the linker config that `swole` supports (avoiding `.cargo/config.toml` `rustflags` conflicts and keeping `mbx` cache keys identical between local dev and CI). Verify UniFFI ELF metadata symbols remain intact for `moq-ffi` and release/Nix builds stay on the standard linker. Target: 3x to 8x faster link step (warm incremental `moq-net` / `moq-wire` edit drops from ~14 s to ~4 to 5 s).
2. **`swole test` adoption**: Bump the `swole` flake input, replace `cargo nextest` + `sh/rs/nextest.sh` + `.config/nextest.toml` with `swole test` (preserving `io-uring` `--jobs 4` and exclusive `benchmark_socket_queues`/`v4l2` `--jobs 1` invocations per `swole`'s `quest/m1/test/README.md`), and remove hardcoded `NEXTEST_TEST_THREADS=4` in `sh/local.sh`.
3. **Polyglot diff-scoped checks and caching**: Replace whole-tree `git write-tree` `memo` snapshots in `sh/dispatch.sh` with `swole`'s per-module content-hashed `mbx-cache` action caching, and switch repo-wide local lints (`markdown` copying every `.md` file to `/tmp`, `shell`, `biome`, `taplo`, `nixfmt`, `justfile`) to `swole`'s diff-scoped runner (keeping full-tree sweeps in `just ci --all` and Nightly). Preserve stacked-PR base resolution before retiring `sh/changed.sh`: when a stacked branch tracks its own pushed head (and may restore a file to `main` relative to its stack parent), local upstream resolution alone sees an empty or wrong diff, so pass an explicitly resolved PR base to `swole` and retain open-PR base metadata lookup (or a cached/configured stack base) when no base is supplied explicitly.

Measure before and after warm edit-to-pass wall and CPU times across (a) non-code `.md`/script edits (target ~15 to 60 s -> ~1 to 3 s), (b) warm Rust crate edits, and (c) cached re-runs.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: ship `swole test` (`quest/m1/test/`), fast-linker (`mold`/`lld`) support compatible with `swole`'s `RUSTFLAGS` handling, and the shared polyglot diff-scoped check/lint/JS runner over `mbx-cache`; check `kixel-ai/swole` releases and flake input `swole` in `flake.nix`

## Related

- [Single cdylib FFI dev build and consolidated Rust integration test binaries](/quest/m4/dev-loops/ffi-and-test-linking.md) - reduces link count before `mold`/`lld` speeds up each link
- [Incremental JS/TS builds, parallel local checks, and cached TypeDoc API checks](/quest/m4/dev-loops/js-incremental.md) - immediate `moq`-side JS speedup that feeds into `swole`'s shared JS/TS support
