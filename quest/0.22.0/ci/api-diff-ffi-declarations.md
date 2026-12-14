# [S] Recognize unchanged records and new UniFFI declarations in the API diff

## Goal

The additive API check accepts a new UniFFI object and a record that embeds an
existing record without treating the generator's declaration order as an API
break. It still rejects changes to existing fields, variants, signatures and
trait requirements.

## Plan

[Per-token watches](https://github.com/moq-dev/moq/pull/11911) reproduced two
false positives against headers generated from `moq-ffi-v0.22.4` and the PR
with the same `uniffi-bindgen-cpp`. Embedding `Grant` in `TokenStatus` moved
the identical `struct Grant` definition earlier, so `sh/api-diff/breaks.awk`
saw a deletion. After aligning that record the checker still rejected the
new `struct FfiConverterTokenWatch;` inside `namespace uniffi`.

Compare declarations by qualified name and kind, preserving order within a
declaration. Cover both cases with minimized generated headers and negative
fixtures for a removed or changed field, a reordered enum and a new required
method. Exercise the same check against the two full headers.
