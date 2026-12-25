# [M] Measure and remove the frame payload copy in native SDK reads

## Goal

Measure the payload copy overhead in `rs/moq-ffi` (`raw_frame` / `media_frame` calling `.to_vec()`) on top of `kixel-ai/rattle2` `snek ffi` v2, and eliminate unnecessary per-frame payload copies across native SDK reads where measurement confirms a real throughput/allocation win.

Non-goals: adding speculative buffer abstractions without before/after measurements, or building throwaway raw-ABI zero-copy workarounds on top of UniFFI.

## Plan

Tracked in [moq-dev/moq#10199](https://github.com/moq-dev/moq/issues/10199).

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/ffi-exporter.md` and gate exporter-dependent zero-copy buffer lending behind `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`) (rejected: keeping `rust2`'s `ffi-exporter`; hand-rolling zero-copy C-ABI escapes on UniFFI).

Today `raw_frame` (`rs/moq-ffi/src/consumer.rs`) calls `frame.payload.to_vec()` and `media_frame` (`rs/moq-ffi/src/media.rs`) calls `frame.payload.copy_to_bytes(...).to_vec()`. UniFFI copies `Vec<u8>` across `RustBuffer`, so this waits on `snek ffi` v2 to run the buffer ownership/lending spike directly on the replacement FFI generator without double wrapper work.

Steps:
- Benchmark frame-read throughput and allocations across native SDK reads before changing the API.
- Prototype zero-copy / borrowed-buffer delivery through `snek ffi` v2 (surfacing any breaking wrapper API trade-offs to the maintainer before finalizing), update all bindings together per `AGENTS.md`, and record before/after numbers.
- Run `just test interop --all`.

Public API: potentially breaking across `moq-ffi` wrappers if buffer ownership changes (confirm with maintainer once measured). Wire: none.

## Required

- [Migrate moq-ffi off UniFFI to rattle2 snek ffi v2](/quest/parked/snek-ffi-v2.md) - runs the zero-copy buffer-lending spike directly on `snek ffi` v2

## Related

- [Shrink FFI future sizes](/quest/0.24/ffi-future-size.md) - sibling `moq-ffi` efficiency work

## Closes

- [#10199](https://github.com/moq-dev/moq/issues/10199)
