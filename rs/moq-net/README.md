[![Documentation](https://docs.rs/moq-net/badge.svg)](https://docs.rs/moq-net/)
[![Crates.io](https://img.shields.io/crates/v/moq-net.svg)](https://crates.io/crates/moq-net)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-net

The Rust networking layer for [Media over QUIC](https://moq.dev): real-time pub/sub with built-in caching, fan-out, and prioritization, on top of QUIC.

At session setup `moq-net` negotiates one of two wire protocols: the simplified [moq-lite](https://datatracker.ietf.org/doc/draft-lcurley-moq-lite/) protocol (the default) or the full IETF [moq-transport](https://datatracker.ietf.org/group/moq/documents/) protocol. This means clients work with any moq-transport CDN.

`link` runs MoQ over an experimental [Kixel link](https://github.com/moq-dev/moq/tree/main/rs/kixel-net) instead, sharing one connection with 1:1 byte streams.

Live media is built on top of this layer using something like [hang](https://github.com/moq-dev/moq/tree/main/rs/hang).

- **Broadcasts**: Discoverable collections of tracks.
- **Tracks**: Named streams of data, split into groups.
- **Groups**: A sequential collection of frames, usually starting with a keyframe.
- **Frame**: A timed chunk of data.

The `async` feature, off by default, includes Lite/IETF sessions, the async wrappers
for the `poll_*` methods, and the announcement `Stream` adapter.
Without it, use the model's `poll_*` APIs and origin driver, polled with explicit
time without a native runtime. This excludes sessions and `clock::run`; the origin's
core serving logic remains available.

The default `unsafe` feature enables lock-free log reads, shared slices of
unfinished frames, and unchecked UTF-8 for inline paths. With
`default-features = false`, `moq-net`, `kixel-net`, and `kio` forbid unsafe Rust, use
mutexes and checked UTF-8, and copy only the requested range of an unfinished
segment. Sealed segments stay shared. You can enable `async` in either build.
Cargo combines features, so check that no other dependency enables `unsafe`
on `moq-net`, `kixel-net`, or `kio`.

## Examples

- [Publishing a chat track](https://github.com/moq-dev/moq/blob/main/rs/moq-tokio/examples/chat.rs)
- [Publishing or consuming a clock track](https://github.com/moq-dev/moq/blob/main/rs/moq-tokio/examples/clock.rs)
