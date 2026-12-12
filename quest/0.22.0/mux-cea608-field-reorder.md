# [S] Fix CEA-608 caption reorder bound sticking after switch to field coding

## Goal

`moq-mux` replaces (rather than taking `Option::max` of) the CEA-608 caption reorder bound on SPS updates and treats any field-coded SPS in an access unit or `avcC`/`hvcC` record as unbounded (`None`), preventing premature caption drops after progressive-to-field switches or mixed parameter sets.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11011](https://github.com/moq-dev/moq/issues/11011)):
- ✅ Plan in `0.22.x-later` (rejected: closing as narrow trigger).

Implementation guidance:
- Fix all three verified sites where `Option::max` treats `None` (unbounded field-coded) as smaller than `Some(k)` (frame-coded):
  1. `rs/moq-mux/src/codec/cea608.rs:77-83,110-112`: in `nal()`, when multiple SPS NALs appear in an access unit, `None` (field-coded) must dominate `Some(k)` instead of `out.reorder.max(...)` keeping `Some(k)`.
  2. `rs/moq-mux/src/container/captions.rs:183-187,219`: in `declare()` and `push()`, replace `live.declared` on SPS updates rather than taking `live.declared.max(reorder)`. Verify whether an SPS arriving before an IDR with a *narrower* progressive bound could prematurely release still-buffered prior-sequence captions, and if so apply narrowing only at the IDR/sequence boundary while immediately relaxing to `None` or a wider bound.
  3. `rs/moq-mux/src/container/fmp4/import.rs:115-128`: in `captioned()`, stop using `.filter_map(...).max()` (which silently drops `None` field-coded SPS entries in a mixed `avcC`/`hvcC` record); return `None` whenever any SPS in the record is field-coded, and `Some(max)` only when every SPS is frame-coded.
- Add regression tests in `rs/moq-mux` covering a progressive-to-field-coded SPS switch mid-stream, an access unit carrying both progressive and interlaced SPS, and a mixed progressive/interlaced `avcC`/`hvcC` record.

Public API: none (crate-internal `moq-mux`). Wire: none.

## Closes

- [#11011](https://github.com/moq-dev/moq/issues/11011)
