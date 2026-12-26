# [S] Return the reload handle from moq-tokio Log::init

## Goal

In `0.23`, `moq_tokio::Log::init` installs the reloadable subscriber and
returns its `LogHandle`, while `Log::init_handle` is removed. `moq-ffi`, the
Rust documentation, and migration notes use the single API, and the relay has
a measured record of the reload-filter read-lock cost.

## Plan

Settled by the maintainer in [#14255](https://github.com/moq-dev/moq/pull/14255)
(`a2edfea521d64b10d706a3581bdf8a3c8c9a145f`) and imported from
[#14256](https://github.com/moq-dev/moq/issues/14256). The rejected designs are
a process-wide `Log::set_level` and keeping both initialization methods.
The implementation PR uses a `!` title because this is a breaking public API
change in the `0.23` milestone.

- In `rs/moq-tokio/src/log.rs`, make `Log::init` build the reload layer and
  return `crate::Result<LogHandle>`, then remove `Log::init_handle`. Keep
  `LogHandle::set_level` and its `RUST_LOG` behavior. Do not add
  `#[must_use]` to `LogHandle`, so an application can write `init()?;` without a
  warning when it never changes the level.
- Update `rs/moq-ffi/src/log.rs` to store the handle returned by `Log::init`
  for its default logging state. Check every in-repository `Log::init` caller,
  examples, and rustdoc link so the returned `Result` is handled and no old
  method remains.
- Add a `0.23` breaking migration entry to `rs/moq-tokio/MIGRATE.md` and the
  relevant `moq-ffi` migration or API documentation. Show the one-line
  replacement from `init_handle()` to `init()` and explain that callers which
  only start logging may discard the returned handle after handling the
  `Result`.
- Add focused tests proving `init` returns a working handle, `set_level`
  reloads the filter, and existing `RUST_LOG` and subscriber-installation
  errors remain unchanged. Keep `LogHandle` public and avoid adding a second
  initialization path.
- Measure the overhead called out by #14256 on `moq-relay` using its existing
  `swole` benchmark machinery or a focused relay benchmark. Compare a
  representative relay event path with a fixed filter and with the reload
  filter, report the per-event read-lock cost in the implementation PR, and
  retain the measurement so future logging changes do not guess at the cost.

Public API: breaking (`moq_tokio::Log::init` returns `LogHandle` and
`Log::init_handle` is removed). Wire: none.

## Closes

- [#14256](https://github.com/moq-dev/moq/issues/14256)
