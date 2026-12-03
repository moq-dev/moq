# [S] Shrink or box oversized moq-cli futures so debug builds never overflow Windows's 1 MiB main stack

## Goal

Debug builds of `moq` (`rs/moq-cli`) run `moq import capture` on Windows's default 1 MiB main-thread stack without overflowing, by shrinking or boxing the oversized futures rather than raising the stack size.

Non-goals: raising the Windows linker stack size or changing `moq-cli` CLI behavior.

## Plan

Discovered during [moq-dev/moq#10169](https://github.com/moq-dev/moq/pull/10169) (`capture-windows`), tracked in [moq-dev/moq#10181](https://github.com/moq-dev/moq/issues/10181).

`rs/moq-cli/src/main.rs` runs `runtime.block_on(run())` directly on the main thread, inlining unboxed `run_stages()`, `spawn_moq()` -> `spawn_server()`, `LocalSet::run_until(drive(...))`, and `Publish::run()` (`rs/moq-cli/src/publish.rs`).

Steps:
- Measure future sizes across `rs/moq-cli/src/main.rs` and `publish.rs` (`std::mem::size_of_val` / `clippy::large_futures`) and box the oversized future boundaries (or slim large stack locals) so debug stack frames fit comfortably inside 1 MiB.
- Add a regression guard (a `size_of_val` test on a 1 MiB thread or `clippy::large_futures` on `moq-cli`) so future edits cannot silently re-grow the main-thread future.
- Verify `moq import capture` in a Windows debug build.

Public API: none. Wire: none.

## Hosts

- windows - reproduce and verify debug `moq import capture` on Windows's 1 MiB main stack

## Related

- [Shrink FFI future sizes](/quest/m4/ffi-future-size.md) - same oversized-future class in `moq-ffi` and `moq-c`

## Closes

- [#10181](https://github.com/moq-dev/moq/issues/10181)
