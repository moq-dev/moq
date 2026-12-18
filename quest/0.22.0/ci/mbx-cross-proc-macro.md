# [M] Cached cross-target Rust builds load the host proc macros they were built against

## Goal

`just ci`'s macOS and Windows cross-lint (`rs_cross`) never fails after an
mbx cache hit because rustc rejects a host proc macro, as in
`E0463: can't find crate for serde` when the restored `serde` metadata expects
another `serde_derive` hash. A restored target artifact always pairs with the
host proc macro the same build uses, and valid hits keep hitting. The cache is
never disabled or bypassed for these targets permanently.

## Plan

Imported 2026-12-17 from [#12126](https://github.com/moq-dev/moq/issues/12126),
seen on aarch64 Linux with Rust 1.98.1 and mbx 2.1.0:

- `rs/moq-msf/src/lib.rs:27` failed on a docs-only change.
- A one-file `extern crate serde;` repro, with the same Apple target,
  dependency directories and restored metadata, failed the same way.
- `RUSTC_LOG=rustc_metadata::locator=info` showed rustc rejecting the host
  `serde_derive` for a hash mismatch.
- Moving aside only the macOS and Windows `libserde-*.rmeta` let
  `MBX_VERIFY=1 CHECK_MODULES=rs_cross just ci` pass, and verification
  reported different contents for both cached serde outputs.

The cross-lint runs through `sh/rs/select.sh cross` (`just rs cross-lint-changed`).
mbx is [jdx/mr-boxington](https://github.com/jdx/mr-boxington), pinned through
the `quest` flake input's nixpkgs.

1. **Reproduce** the one-file case and compare the cached serde action's key
   and inputs (`mbx explain`) with this build's: the proc-macro dylib's path
   and SVH, `-C metadata`, `--extern` paths, and the environment the cross
   build sets. Name the input that differs between the build that wrote the
   cached `.rmeta` and this one.
2. **Fix where the cause is**:
   - If mbx's key omits an input that changes the proc macro's hash, fix it
     upstream and bump mbx through `kixel-ai/quest`'s nixpkgs and this
     repository's `quest` flake input. Posting outside our organizations is
     the maintainer's, so draft the report as
     [discussion #1044](https://github.com/jdx/mr-boxington/discussions/1044)
     was and put its posting under this quest's `## Waiting`.
   - If this repository's cross-build environment makes host proc macros
     differ between runs or hosts, fix it here.
3. **Verify**: a cache populated by one run and reused by a cross-lint that
   rebuilt its host proc macros loads them, and `mbx` reports the hits. Keep
   a check that would have caught the mismatch where it is cheap, such as a
   key test upstream or a repro script here.

Public API: none. Wire: none.

## Hosts

- linux - the cross-lint runs from Linux

## Closes

- [#12126](https://github.com/moq-dev/moq/issues/12126)
