# [S] Require a compatible moq-ffi when publishing Python token watches

## Goal

A Python install or upgrade of the first `moq-rs` release with token watches
must resolve a `moq-ffi` that exports them, including when an older patch in the same
minor is already installed.

## Plan

[Per-token watches](https://github.com/moq-dev/moq/pull/11911) reproduced
`ImportError` on `import moq` with bindings generated from `moq-ffi-v0.22.4`.
The `~= 0.22.0` dependency accepts that version, which lacks `MoqTokenStatus`.
The wrapper release workflow checks PyPI availability but leaves wheel
dependency metadata to the package.

Before the additive cut, make packaging set the published wrapper's
compatible-release floor from the FFI version the release workflow already
resolves. The actual patch is assigned on `release`, so test with a sample
release version and keep local workspace resolution working. Check the wheel
metadata and upgrade from the preceding FFI in a fresh environment. Verify
that the installed wrapper imports and exposes `TokenWatch`.
