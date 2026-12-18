# [S] Fix libstdc++.so.6 loading in Tests (rs tsan media)

## Goal

`Tests (rs tsan media)` loads `libstdc++.so.6` and runs `moq-ffi`, `moq-transcode`, and `moq-audio` cleanly under ThreadSanitizer on hosted `ubuntu-24.04` inside `.#rs`.

Non-goals: disabling `moq-ffi`, `moq-video/openh264`, `moq-transcode`, or `moq-audio` in `sh/rs/tsan.sh`, or skipping TSan instrumentation of vendored OpenH264.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12366](https://github.com/moq-dev/moq/issues/12366) (active red Nightly release-check failure on `Tests (rs tsan media)`, added in [moq-dev/moq#11918](https://github.com/moq-dev/moq/pull/11918), job [49861876376](https://github.com/moq-dev/moq/actions/runs/49861876376/job/153648598537)).

In `.#rs` on hosted `ubuntu-24.04`, `moq-ffi`'s TSan test binary (the only crate in the graph pulling C++ via `moq-video/openh264` in dev-dependencies) fails before running any test when `nextest` invokes `--list`: `error while loading shared libraries: libstdc++.so.6: cannot open shared object file`, preventing `moq-ffi`, `moq-transcode`, and `moq-audio` from running.

Approach:
- Inspect the `moq-ffi` TSan test binary (`ldd` / `readelf -d`) built by `bash sh/rs/tsan.sh media` inside `nix develop .#rs` on Linux x86_64 to confirm whether rustup nightly links against Nix's glibc interpreter without an RPATH to `stdenv.cc.cc.lib` (`libstdc++.so.6`) or omits `LD_LIBRARY_PATH` / `-Wl,-rpath`.
- Fix the linker/runtime library path cleanly in `sh/rs/tsan.sh` (or `flake.nix`'s `.#rs` shell if appropriate for all C++-linking nightly binaries) without masking TSan findings or breaking local builds.
- Run `bash sh/rs/tsan.sh media` on x86-64 Linux inside `nix develop .#rs` and verify `moq-ffi`, `moq-transcode`, and `moq-audio` all list and pass cleanly under ThreadSanitizer (and fix or file any genuine TSan races revealed once they run).

Public API: none. Wire: none.

## Hosts

- linux - `sh/rs/tsan.sh` is Linux x86_64 TSan inside `.#rs`
- x86_64 - reproduces the hosted `ubuntu-24.04` TSan media lane

## Closes

- [#12366](https://github.com/moq-dev/moq/issues/12366)

## Related

- [Every release candidate runs moq's release checks](/quest/0.22.0/ci/release-checks.md) - includes `Tests (rs tsan media)` as a release-gating member
- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - Nightly triage that reported this failure
