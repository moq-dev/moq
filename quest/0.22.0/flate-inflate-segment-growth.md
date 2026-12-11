# [XS] Port incremental inflate segment growth from release to main

## Goal

Port PR `#11192`'s incremental `Output` segment growth (doubling from `CHUNK` up to `SEGMENT`, sizing capacity to length, with `output_grows_with_what_is_produced`) from `release` into `rs/moq-net/src/model/flate.rs` on `main`, eliminating the eager 1 MiB pre-allocation before decompression produces output.

Non-goals: changing the deflate wire format, frame limits, or JS flate decoder.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11199](https://github.com/moq-dev/moq/issues/11199)): ✅ port the `release` fix into `main` now in `0.22.0` rather than waiting for the next pre-cut `release`-to-`main` merge.

- On `main`, `Output::spare` (`rs/moq-net/src/model/flate.rs:213`) still allocates `vec![0; (self.size - written).min(SEGMENT)]` (1 MiB) before `Decompress::decompress` runs, contradicting `Decoder::frame`'s doc comment (`:113-116`).
- Cherry-pick or port commits `3e9145701e` (`fix(net): grow an inflating frame's segment with its output`) and `fce8aca914` (`fix(net): size an inflating segment's capacity to its length`) from `origin/release` (merged in [moq-dev/moq#11192](https://github.com/moq-dev/moq/pull/11192)) into `rs/moq-net/src/model/flate.rs` and `rs/moq-net/src/model/flate/test.rs`.
- Verify `output_grows_with_what_is_produced` and the full `moq-net` flate suite pass on `main`.

Public API: none. Wire: none.

## Closes

- [#11199](https://github.com/moq-dev/moq/issues/11199)
