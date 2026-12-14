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

At the additive cut, set the compatible-release floor of the published wrapper
to the first FFI patch shipping the types. Keep local workspace resolution
working. Test an upgrade from the preceding FFI in a fresh environment and
verify that the installed wrapper imports and exposes `TokenWatch`.

## Waiting

- moq-dev/moq: the release candidate containing [per-token watches](https://github.com/moq-dev/moq/pull/11911) has a known moq-ffi patch version. Check the release candidate's crate manifest before publishing moq-rs.
