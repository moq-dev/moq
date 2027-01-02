---
title: Repository map
description: Find the implementation, examples, tests, and reference docs for a MoQ feature
---

# Repository map

Use this page when changing MoQ itself. To build an application, start with
[Libraries](/lib/) and [Examples](/setup/examples). For build commands and the
local feedback loop, see [Development](/setup/dev).

## Find the implementation

Paths below are relative to the [repository root](https://github.com/moq-dev/moq).
Rust and TypeScript implement the protocol independently; the other languages
wrap the Rust core. [Layers](/lib/layers) maps the binding namespaces.

| Working on | Start here | Orientation |
| --- | --- | --- |
| Broadcast discovery, subscriptions, caching, groups, frames | [`rs/moq-net`](https://github.com/moq-dev/moq/tree/main/rs/moq-net), [`js/net`](https://github.com/moq-dev/moq/tree/main/js/net) | [moq-lite](/concept/moq-lite) |
| QUIC state machine, sockets, `io_uring`, and congestion control | [`rs/kuic`](https://github.com/moq-dev/moq/tree/main/rs/kuic), [`rs/kuic-sock`](https://github.com/moq-dev/moq/tree/main/rs/kuic-sock), [`rs/moq-uring`](https://github.com/moq-dev/moq/tree/main/rs/moq-uring), [`rs/kongest`](https://github.com/moq-dev/moq/tree/main/rs/kongest) | [Transport](/concept/transport) |
| Connecting, listening, TLS, WebSocket/stream fallback (QMux) | [`rs/moq-tokio`](https://github.com/moq-dev/moq/tree/main/rs/moq-tokio), [`rs/moq-crypto`](https://github.com/moq-dev/moq/tree/main/rs/moq-crypto), [`rs/qmux`](https://github.com/moq-dev/moq/tree/main/rs/qmux), [`js/qmux`](https://github.com/moq-dev/moq/tree/main/js/qmux), [`js/net/src/connection`](https://github.com/moq-dev/moq/tree/main/js/net/src/connection) | [Transport](/concept/transport) |
| Relay routing, clustering, HTTP, configuration | [`rs/moq-relay`](https://github.com/moq-dev/moq/tree/main/rs/moq-relay) | [Relay](/bin/relay/) |
| Authorization and path permissions | [`rs/moq-auth`](https://github.com/moq-dev/moq/tree/main/rs/moq-auth), [`js/auth`](https://github.com/moq-dev/moq/tree/main/js/auth) | [Authentication](/bin/relay/auth) |
| Media catalogs, MSF, and frame containers | [`rs/hang`](https://github.com/moq-dev/moq/tree/main/rs/hang), [`js/hang`](https://github.com/moq-dev/moq/tree/main/js/hang), [`rs/moq-msf`](https://github.com/moq-dev/moq/tree/main/rs/moq-msf), [`js/msf`](https://github.com/moq-dev/moq/tree/main/js/msf) | [hang](/concept/hang) |
| Recording broadcasts and serving stored tracks | [`rs/moq-archive`](https://github.com/moq-dev/moq/tree/main/rs/moq-archive), [`rs/moq-cli/src/archive.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-cli/src/archive.rs) | [Archives](/concept/archives) |
| Importing and exporting media formats | [`rs/moq-mux`](https://github.com/moq-dev/moq/tree/main/rs/moq-mux) | [Muxing](/lib/rs/moq-mux) |
| Browser capture, playback, WASM audio fallback, and controls | [`js/publish`](https://github.com/moq-dev/moq/tree/main/js/publish), [`js/watch`](https://github.com/moq-dev/moq/tree/main/js/watch), [`js/browser`](https://github.com/moq-dev/moq/tree/main/js/browser), [`js/libav`](https://github.com/moq-dev/moq/tree/main/js/libav) | [TypeScript](/lib/js/) |
| Browser reactive state and cleanup | [`js/signals`](https://github.com/moq-dev/moq/tree/main/js/signals) | [Signals](/lib/js/signals) |
| Native capture, codecs, rendering, and playback | [`rs/moq-audio`](https://github.com/moq-dev/moq/tree/main/rs/moq-audio), [`rs/moq-video`](https://github.com/moq-dev/moq/tree/main/rs/moq-video), [`rs/moq-transcode`](https://github.com/moq-dev/moq/tree/main/rs/moq-transcode), [`rs/moq-watch`](https://github.com/moq-dev/moq/tree/main/rs/moq-watch) | [Audio](/lib/rs/moq-audio), [video](/lib/rs/moq-video) |
| CLI, GStreamer plugin, and protocol gateways | [`rs/moq-cli`](https://github.com/moq-dev/moq/tree/main/rs/moq-cli), [`rs/moq-gst`](https://github.com/moq-dev/moq/tree/main/rs/moq-gst), and `rs/moq-{rtmp,srt,webrtc,rtsp,hls}` | [Applications](/bin/) |
| Language bindings | [`rs/moq-ffi`](https://github.com/moq-dev/moq/tree/main/rs/moq-ffi), active [`py/`](https://github.com/moq-dev/moq/tree/main/py), [`cpp/moq/`](https://github.com/moq-dev/moq/tree/main/cpp/moq), [`c/moq/`](https://github.com/moq-dev/moq/tree/main/c/moq), maintenance-only [`rs/libmoq`](https://github.com/moq-dev/moq/tree/main/rs/libmoq), [`swift/`](https://github.com/moq-dev/moq/tree/main/swift), [`kt/`](https://github.com/moq-dev/moq/tree/main/kt), [`go/`](https://github.com/moq-dev/moq/tree/main/go) | [Binding layers](/lib/layers) |
| Rooms, chat, stats tracks, and application data | [`js/room`](https://github.com/moq-dev/moq/tree/main/js/room), [`rs/moq-json`](https://github.com/moq-dev/moq/tree/main/rs/moq-json), [`js/json`](https://github.com/moq-dev/moq/tree/main/js/json), [`rs/moq-stats`](https://github.com/moq-dev/moq/tree/main/rs/moq-stats), [`js/stats`](https://github.com/moq-dev/moq/tree/main/js/stats) | [Rooms](/lib/js/room), [JSON tracks](/lib/js/json), [Stats](/concept/stats) |
| Paths, transport traits, relay route selection (sans-IO), and the Kixel link with its tunnels and datagram flows | [`rs/kixel-net`](https://github.com/moq-dev/moq/tree/main/rs/kixel-net), [`rs/moq-net/src/link.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-net/src/link.rs) (MoQ over it, and tracks pushed to a listener), [`js/kixel-net`](https://github.com/moq-dev/moq/tree/main/js/kixel-net) (its browser edge, tunnels alone) | [Route proof](https://github.com/moq-dev/moq/tree/main/rs/kixel-net/verify), [Kixel draft](/draft/kixel) |
| Proven [Rattle](https://github.com/kixel-ai/rattle) crates and their `snek` toolchain | [`rattle`](https://github.com/moq-dev/moq/tree/main/rattle), [`snek.toml`](https://github.com/moq-dev/moq/blob/main/snek.toml) | [Rattle crates](https://github.com/moq-dev/moq/blob/main/rattle/README.md) |
| Async primitives and deterministic time | [`rs/kio`](https://github.com/moq-dev/moq/tree/main/rs/kio), [`js/clock`](https://github.com/moq-dev/moq/tree/main/js/clock) | [Rust conventions](/lib/rs/#conventions), [clock](/lib/js/clock) |

## Find the surrounding work

| Need | Where to look |
| --- | --- |
| A runnable consumer | [Examples](/setup/examples), [`demo/`](https://github.com/moq-dev/moq/tree/main/demo) |
| Protocol and format definitions | [`drafts/`](https://github.com/moq-dev/moq/tree/main/drafts), rendered as [Internet-Drafts](/draft/) |
| Cross-language tests, vectors, and fuzzing | [`test/README.md`](https://github.com/moq-dev/moq/blob/main/test/README.md), [`test/justfile`](https://github.com/moq-dev/moq/blob/main/test/justfile), [`vectors/`](https://github.com/moq-dev/moq/tree/main/vectors), [`fuzz/`](https://github.com/moq-dev/moq/tree/main/fuzz) |
| Android device and emulator tests | [`rs/moq-android-test`](https://github.com/moq-dev/moq/tree/main/rs/moq-android-test) and [`kt/android-test`](https://github.com/moq-dev/moq/tree/main/kt/android-test), run by `just rs android-test` and `just kt android-test` ([`kt/README.md`](https://github.com/moq-dev/moq/blob/main/kt/README.md#local-development)) |
| Performance measurements and network shaping | [`bench/README.md`](https://github.com/moq-dev/moq/blob/main/bench/README.md), [`rs/moq-bench`](https://github.com/moq-dev/moq/tree/main/rs/moq-bench), [`rs/moq-shaper`](https://github.com/moq-dev/moq/tree/main/rs/moq-shaper), `rs/*/benches/`, `js/*/bench/` |
| Build and check selection | [`justfile`](https://github.com/moq-dev/moq/blob/main/justfile), [`sdk/justfile`](https://github.com/moq-dev/moq/blob/main/sdk/justfile), language justfiles, [`sh/dispatch.sh`](https://github.com/moq-dev/moq/blob/main/sh/dispatch.sh) and [`sh/dispatch.d/`](https://github.com/moq-dev/moq/tree/main/sh/dispatch.d), [`quest.toml`](https://github.com/moq-dev/moq/blob/main/quest.toml) |
| CI, Nix, and packaging | [`.github/workflows/`](https://github.com/moq-dev/moq/tree/main/.github/workflows), [`packaging/`](https://github.com/moq-dev/moq/tree/main/packaging), [`nix/`](https://github.com/moq-dev/moq/tree/main/nix), [`infra/`](https://github.com/moq-dev/moq/tree/main/infra), [`sh/`](https://github.com/moq-dev/moq/tree/main/sh) |
| Agent skill | [`skills/moq/SKILL.md`](https://github.com/moq-dev/moq/blob/main/skills/moq/SKILL.md), [Coding agents](/setup/agent) |
| Generated binding ownership | [`rs/moq-ffi/AGENTS.md`](https://github.com/moq-dev/moq/blob/main/rs/moq-ffi/AGENTS.md), [FFI release layout](https://github.com/moq-dev/moq/blob/main/.github/ffi.md) |
| Contribution and release workflow | [`CONTRIBUTING.md`](https://github.com/moq-dev/moq/blob/main/CONTRIBUTING.md), [`RELEASE.md`](https://github.com/moq-dev/moq/blob/main/RELEASE.md) |

## Read the right version

`main` is the development trunk; `release` is what ships. A package installed
from a registry may differ from the source linked here. For application work,
use the API reference and examples matching the installed version. For a
repository change, use this checkout's source and `doc/` pages. See
[Upgrade](/setup/upgrade) for migration guides.

This site explains what to choose and where to start. Exact signatures live
in Rustdoc and TSDoc next to the source, command options in `--help`, and wire
formats in `drafts/`. The [Rust](/lib/rs/) and [TypeScript](/lib/js/) indexes
lead to package references.

## Working with an agent

Start with the root [`AGENTS.md`](https://github.com/moq-dev/moq/blob/main/AGENTS.md)
and the nested instructions along the path being changed. Its Public API,
Wire & Sync section names the implementations and bindings that change together.
See [Coding agents](/setup/agent#working-in-this-repository) for the repository
workflow; installing the application-building skill is unnecessary for a
checkout that already contains these instructions.

## Upstreams and downstreams

- **Upstreams**: `moq-dev/web-transport`, `moq-dev/kodecs`, `kixel-ai/rattle`, `kixel-ai/snek`, `kixel-ai/rind`, `kixel-ai/swole`, `kixel-ai/klaw`, `kixelated/mp4-atom`, and `kixel-ai/quest`.
- **Downstreams**: `moq-dev/obs` (OBS plugin, `@moq/obs`, and `moq-ingest`), `moq-dev/studio`, `moq-dev/moq.dev`, `moq-dev/hang.live`, and `kixel-ai/rust2` (`moq-net` consumer).
