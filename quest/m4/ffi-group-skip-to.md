# [M] Bindings resume a group read at a frame index

## Goal

A Go, Python, Swift, Kotlin, Dart, C, or C++ caller that read a group's metadata can start
its payload read at `MoqMetaGroup::index()` without fetching the whole group and counting
frames.

## Plan

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ add `MoqGroupConsumer::skip_to(index)`
to `moq-ffi` (`rs/moq-ffi/src/consumer.rs`), mirroring Rust's public
`group::Consumer::skip_to`, and expose it in every wrapper (py, go, swift, kt, dart) and
libmoq where group reads exist (rejected: a `frame_start` on `MoqFetchGroupOptions`, which
only fetch reads could use).

Decided 2026-12-03 (maintainer, [moq-dev/moq#10382](https://github.com/moq-dev/moq/pull/10382)
item 10): `MoqMetaGroup::index()` left moq-ffi and every binding before 0.22
([moq-dev/moq#10550](https://github.com/moq-dev/moq/pull/10550)) because no binding read could
start at it; add it back here with the resume read. Rust `moq_net::meta::Group::index()` and
JS `meta.Group.index` keep theirs.

Run `just test interop --all`, since it changes `moq-ffi`.

Public API: additive in `moq-ffi`, libmoq, and every wrapper. Wire: none.

## Closes

- [#10540](https://github.com/moq-dev/moq/issues/10540)

## Related

- [Binding metadata consumers](/quest/m3/binding-metadata-consumers.md) - binding access to group metadata
