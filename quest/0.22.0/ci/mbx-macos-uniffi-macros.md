# [M] Fix native macOS mbx libuniffi_macros E0463 metadata mismatch

## Goal

Reproduce the native aarch64 macOS `mbx` `libuniffi_macros` metadata-hash mismatch (`E0463`) in a private cache, identify which input diverges across builds, and apply a targeted fix or workaround so native macOS `just ci` Rust tests get warm `mbx` hits without `E0463`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12508](https://github.com/moq-dev/moq/issues/12508)):

- ✅ Track as a standalone macOS CI quest for an immediate fix rather than blocking behind `/quest/0.22.0/ci/mbx-cross-proc-macro.md`'s upstream `mr-boxington` wait (rejected: folding into `mbx-cross-proc-macro.md`; closing as duplicate).

Context: on aarch64 macOS with Rust 1.98.1, native `just ci` Rust tests failed twice at `rs/moq-ffi/src/test.rs:11033` (even after clearing the checkout `target/`), running before `rs_cross` (so [moq-dev/moq#12476](https://github.com/moq-dev/moq/pull/12476)'s cross-lint-only workaround does not apply). Running:

```bash
RUSTC_LOG=rustc_metadata::locator=info rustc --crate-type lib --emit metadata -o /dev/null \
  -L dependency=target/debug/deps --extern uniffi="$(echo target/debug/deps/libuniffi-*.rlib)" - <<<'extern crate uniffi;'
```

rejected `libuniffi_macros-*.dylib` because cached `uniffi` expected a different `uniffi_macros` metadata hash than the restored/rebuilt dylib provided.

Steps:

- Reproduce cleanly with a private local native `mbx` cache on aarch64 macOS, comparing against [moq-dev/moq#12126](https://github.com/moq-dev/moq/issues/12126)'s `CARGO_HOME` trigger without assuming the same cause.
- Identify which rustc, Cargo, macOS SDK, or Nix input changes `libuniffi_macros`'s metadata hash without changing its `mbx` action key.
- Apply the narrowest fix or targeted workaround (keeping `mbx` warm hits intact; never disabling `mbx` permanently) and verify repeated native macOS `just ci` Rust test runs hit warm `mbx` cache entries for `moq-ffi` dependencies without `E0463`.
- File or update an upstream `mr-boxington` follow-up issue if the root cause lies in `mbx`.

Public API: none. Wire: none.

## Hosts

- macos - reproduces on native aarch64 macOS mbx builds

## Closes

- [#12508](https://github.com/moq-dev/moq/issues/12508)

## Related

- [Cached cross-target Rust builds load the host proc macros they were built against](/quest/0.22.0/ci/mbx-cross-proc-macro.md) - sibling cross-lint proc-macro hash mismatch waiting on upstream `mr-boxington`
