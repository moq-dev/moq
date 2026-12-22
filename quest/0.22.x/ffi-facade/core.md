# [L] Add the facade crate with sessions, publishing and subscribing

## Goal

`rs/moq-facade` exports through rust2 with no refusals and covers what `rs/moq-ffi`'s `session`, `server`, `origin`, `producer`, `consumer`, `datagram`, `demand`, `bandwidth`, `auth`, `identity`, `error` and `log` modules offer today. Nightly exports it and runs a C program that publishes and subscribes through it.

## Plan

- Add the crate with `publish = false` and `[lib] name = "moq"`, since the library's name becomes every C name's prefix. `rs/libmoq` has that library name too, so set `doc = false` as `rs/moq-cli` does (both would document into `target/doc/moq`), and build only an `rlib` (both would write `libmoq.a`). The workspace lints and tests it like any other crate.
- Start from rust2's stand-in ([`common.rs.in`](https://github.com/kixel-ai/rust2/blob/main/xtask/src/moq/common.rs.in), [`tokio.rs.in`](https://github.com/kixel-ai/rust2/blob/main/xtask/src/moq/tokio.rs.in)), and replace its globs with named items. [Writing a facade](https://github.com/kixel-ai/rust2/blob/main/ffi/FACADE.md) describes the loop: run `rust2-ffi --census`, fix the most refused construct, repeat.
- The facade owns the worker runtime, as `rs/moq-ffi/src/ffi.rs` does: started on first use, stopped once at process exit, and readable after a `fork` without starting it. Reuse that code rather than writing a second runtime.
- Durations handed out saturate at `i64::MAX` nanoseconds, as `ffi::duration` does now.
- Build the publishing handles to the `0.23` rule in [ffi-route-ownership](/quest/0.23/ffi-route-ownership.md) from the start. Nothing ships from this crate, so no `0.22` user sees the change.
- Add a `just` recipe that runs the census and the export with the exporter from the flake's `rust2` input, bumping that pin if it lacks what the facade needs. Call it from Nightly alone. It fails on any refusal and reports the export's time, the exported item count and the release library's size.
- In the crate's README, map each `moq-ffi` item to its facade counterpart, or say why it is left out. A test fails when `moq-ffi` gains an exported item the map lacks, so the two can't drift silently.

Check: the C program publishes a broadcast and reads a group back over a real local session. Rust tests cover the runtime's shutdown and each publishing handle keeping its broadcast live.

Public API: none, since the crate is unpublished. Wire: none.

## Related

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - ships this crate
- [Keep a binding's broadcast live while any publishing handle is alive](/quest/0.23/ffi-route-ownership.md) - the ownership rule to build in
