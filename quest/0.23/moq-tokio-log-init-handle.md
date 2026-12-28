# [S] Return the reload handle from moq-tokio Log::init

## Goal

In `0.23`, `moq_tokio::Log::init` is the single tracing initialization entry point: it installs the reloadable subscriber (absorbing `Log::init_handle` and the `_plugin`-gated `Log::init_tracing` used by `moq-gst`), returns `Result<LogHandle>`, and exposes a clean custom tracing layer hook so embedders and `moq-ffi` (including `/quest/0.24/ffi-host-log-stream.md`) can attach custom sinks without private feature gates. `moq-ffi`, `moq-gst`, docs, and migration notes use this single API, and the relay has a measured record of the reload-filter read-lock cost.

## Plan

Settled by the maintainer in [#14255](https://github.com/moq-dev/moq/pull/14255)
(`a2edfea521d64b10d706a3581bdf8a3c8c9a145f`) and imported from
[#14256](https://github.com/moq-dev/moq/issues/14256). The rejected designs are
a process-wide `Log::set_level` and keeping both initialization methods.
The implementation PR uses a `!` title because this is a breaking public API
change in the `0.23` milestone.

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ expand this quest to also absorb `moq-tokio/_plugin`'s `Log::init_tracing` (so `moq-gst` uses the public `Log` API with zero `_plugin` feature gate) and provide a clean custom tracing layer hook (for embedders and `/quest/0.24/ffi-host-log-stream.md`) inside one unified `Log` API.

- In `rs/moq-tokio/src/log.rs`, make `Log::init` build the reload layer and
  return `crate::Result<LogHandle>`, remove `Log::init_handle`, and replace the
  `#[cfg(feature = "_plugin")] Log::init_tracing` workaround with clean public
  support (e.g., `Log::init_with_layer` or `Log::layer` / `try_init` semantics
  safe for plugins like `moq-gst` where a host may already have installed a
  global subscriber, plus a custom `tracing_subscriber::Layer` hook). Keep
  `LogHandle::set_level` and its `RUST_LOG` behavior. Do not add
  `#[must_use]` to `LogHandle`, so an application can write `init()?;` without a
  warning when it never changes the level.
- Remove the `_plugin` feature from `rs/moq-tokio/Cargo.toml` and `rs/moq-gst/Cargo.toml` (coordinating with [retire-private-cross-crate-features](/quest/0.23/retire-private-cross-crate-features.md)).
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
