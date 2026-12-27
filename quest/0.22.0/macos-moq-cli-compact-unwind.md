# [S] Keep the macOS moq-cli test link within compact-unwind limits

## Goal

On Apple Silicon, `nix develop --command quest gate just ci` links and runs
the full `moq-cli` binary test suite with warnings denied. Preserve panic
unwinding, backtraces and release behavior. No API or wire changes.

## Hosts

- macos - reproduce and verify the native arm64 link in the root Nix shell

## Plan

Decided 2026-12-27 (afk, /quest-afk): ✅ reduce the measured unwind data.
Even a test-only `-Wl,-no_warn_compact_unwind` would hide a recurrence.

1. Reproduce with a CLI-affecting diff. Record the actual linker path, version
   and arguments behind the compiler driver in the root shell. The issue
   reports Xcode ld 27200, but `.cargo/config.toml` pins no macOS linker.
   To repeat the strict test selection independently of the diff, run there:

   ```sh
   mkdir -p .tmp
   printf '%s\n' rs/moq-cli/src/main.rs > .tmp/cli.paths
   CI_STRICT=1 NEXTEST_PROFILE=ci quest gate just rs test-changed .tmp/cli.paths
   ```

   Confirm `sh/rs/select.sh` selects `workspace-features/moq-cli` and defaults
   plus capture, transcode, play and openh264. `just rs test` runs nextest
   with `CARGO_BUILD_WARNINGS=deny`. Interop warned on a regular build too.
2. Compare `otool -l` on both executables. The issue measured `__eh_frame`
   at `0x19c819c` (27 MB) in the test, beyond ld's 16 MB DWARF offset limit.
   Match `llvm-dwarfdump --eh-frame` function ranges to `nm -n` and a temporary
   `-Wl,-map,<file>` link map. Sum frame record bytes by object. Isolate Rust
   tests, transcode and OpenH264/C++ with one-feature-at-a-time comparisons.
3. Trim redundant code or tune test-profile `opt-level` or `codegen-units`
   for the largest contributors. Split tests only for measured duplication.
   The CLI has no library test target and reuses its test executable to run
   commands (#11311). Test inherits dev's line tables. Changing `debug` or
   `strip` targets debug records, not runtime unwind data. Try macOS test-only
   `-Wl,-dead_strip` only if absent and the map shows unused code. Keep the
   smallest effective change and report before/after section sizes.
4. Keep the strict selection above as a regression check on Apple Silicon
   under the same Nix shell and linker. Show it fails before and passes after,
   including process tests and a panic/backtrace check. Rerun the Goal command,
   verify the `moq` tests actually ran, and smoke-test release `moq --help`.

## Closes

- [#14542](https://github.com/moq-dev/moq/issues/14542)

## Related

- [#14421](https://github.com/moq-dev/moq/pull/14421) - reported strict gate failure
- [#11311](https://github.com/moq-dev/moq/pull/11311) - single-binary process tests
