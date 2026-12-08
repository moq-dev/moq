# [M] Measure and remove the frame payload copy in native SDK reads

## Goal

Measure the payload copy overhead in `rs/moq-ffi` (`raw_frame` / `media_frame` calling `.to_vec()`) on top of the `rust2` exporter, and eliminate unnecessary per-frame payload copies across native SDK reads where measurement confirms a real throughput/allocation win.

Non-goals: adding speculative buffer abstractions without before/after measurements.

## Plan

Tracked in [moq-dev/moq#10199](https://github.com/moq-dev/moq/issues/10199).

Today `raw_frame` (`rs/moq-ffi/src/consumer.rs`) calls `frame.payload.to_vec()` and `media_frame` (`rs/moq-ffi/src/media.rs`) calls `frame.payload.copy_to_bytes(...).to_vec()`. This waits on [ffi-exporter](/quest/m3/ffi-exporter/switch-bindings.md) so the buffer ownership/lending spike runs directly on `rust2-ffi` without double wrapper work.

Steps:
- Benchmark frame-read throughput and allocations across native SDK reads before changing the API.
- Prototype zero-copy / borrowed-buffer delivery through `rust2-ffi` (surfacing any breaking wrapper API trade-offs to the maintainer before finalizing), update all bindings together per `AGENTS.md`, and record before/after numbers.
- Run `just test interop --all`.

Public API: potentially breaking across `moq-ffi` wrappers if buffer ownership changes (confirm with maintainer once measured). Wire: none.

## Required

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter/switch-bindings.md) - runs the zero-copy spike on `rust2-ffi`

## Related

- [Shrink FFI future sizes](/quest/m4/ffi-future-size.md) - sibling `moq-ffi` efficiency work

## Closes

- [#10199](https://github.com/moq-dev/moq/issues/10199)
