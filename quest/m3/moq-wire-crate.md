# [L] Move wire protocols and sessions out of moq-net into moq-wire

## Goal

After [kixel-net](/quest/m3/kixel-net/extract.md) moves media-agnostic primitives (`Path`, `Identity`, `Prefixes`, `transport` traits, `auth`, `goaway`, `probe`) and the `route/` router down into `rs/kixel-net`, keep `moq-net` as the transport-agnostic pub/sub data model (`origin`, `broadcast`, `track`, `group`, `frame`, `announce`, `cache`, `time`, `bandwidth`, `stats`, plus re-exports of `kixel-net`'s core types) and move the MoQ wire/session engines (`lite/`, `ietf/`, wire routing adapters, `Client`, `Server`, `Driver`, `Session`) up into a new `moq-wire` crate depended on by `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, and `libmoq`. Editing MoQ wire/session code (`lite/`, `ietf/`, wire routing adapters, `Client`/`Server`/`Driver`) then rebuilds ~6 crates instead of cascading across all 41 workspace crates, while media/mux/gateway crates keep their `moq-net` model imports and `moq-tokio`/`moq-uring` re-export session types so application callers need not add `moq-wire` directly.

Non-goals: forcing application users of `moq-tokio` to import a third crate; duplicating `kixel-net`'s `route/` or `goaway` types back into `moq-wire`; changing wire behavior or runtime semantics; delaying the `0.22.0` cut (this quest requires the `0.22.0` release cut and [single-session moq-net](/quest/m3/kixel-net/single-session.md), so it runs after `0.22.0` and the `kixel-net` extraction).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- `moq-net` split: ✅ keep `moq-net` as the data model and move wire/session (`lite/`, `ietf/`, wire routing adapters, `Client`, `Server`, `Driver`, `Session`) up into `moq-wire` behind `moq-tokio` and `moq-uring` (rejected: extracting `moq-api` below `moq-net` with re-exports; 5-crate split `model`/`lite`/`ietf`/`route`/`moq-net`; keeping `moq-net` as one crate).

Decided 2026-12-06 (maintainer, `/quest-plan` on [kixel-net](/quest/m3/kixel-net/README.md)), amended 2026-12-07: ✅ supersedes the `route::Node`, `transport`, `auth`, and `goaway` placement above. [Extract kixel-net](/quest/m3/kixel-net/extract.md) and [single-session moq-net](/quest/m3/kixel-net/single-session.md) run first, moving sans-IO `Path`, `Identity`, `Prefixes`, `transport`, `auth`, `goaway`, `probe`, and `route/` down into `rs/kixel-net` below `moq-net` (with re-exports in `moq-net`). This quest then moves the MoQ wire/session engines (`lite/`, `ietf/`, `Client`, `Server`, `Driver`, `Session`, `discovery.rs`, and wire `coding/`) up into `rs/moq-wire`, while `kixel-00-wip` async link framing lives in sibling crate `rs/kixel-wire` beside `rs/moq-wire` (not inside `rs/kixel-net`), preserving the 41-crate incremental-build isolation across both protocols.

Baseline (2026-11-28 workspace import audit):

- ~25 workspace crates (`hang`, `moq-mux`, `moq-video`, `moq-audio`, `moq-transcode`, `moq-hls`, `moq-archive`, `moq-json`, `moq-e2ee`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `moq-gst`, `moq-bench`, `moq-boy`, `qmux`, etc.) depend on `moq-net` in production code for the data model (`origin`, `broadcast`, `track`, `group`, `frame`, `announce`, `time`, `bandwidth`, `Error`, `varint`).
- `route::Node`, `transport`, `auth`, and `goaway` now live in `kixel-net` below `moq-net` (per the 2026-12-06 decision above), while `moq-net` keeps the MoQ data model and pluggable routing trait and `moq-wire` takes the MoQ wire-protocol engines (`lite/`, `ietf/`) and session drivers (no reverse dependency).
- Only ~6 crates (`moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, `libmoq`) drive wire sessions (`Client`, `Server`, `Driver`, `Session`) in production.
- [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872) moved `moq-net`'s inline tests into their own files beside their modules, so the move carries each module's test files with it. The white-box suites (such as `ietf/publisher/serve_tests.rs` and `lite/subscriber/tests.rs`) stay in-crate and move with the wire code.

Approach:

1. Create `rs/moq-wire` (published on crates.io in lockstep with `moq-net` via `release-plz`), moving `lite/`, `ietf/`, MoQ wire routing adapters, `client.rs`, `server.rs`, `session.rs`, `driver.rs`, `discovery.rs`, and wire `coding/` into it, depending on `moq-net` (and `kixel-net`). Leave `route/`, `transport`, `auth`, and `goaway` in `kixel-net` (re-exported by `moq-net`).
2. Keep `moq-net` as the data-model and routing-interface crate (with `moq-net/async` for async model wrappers only). Preserve `moq-tokio`'s existing root `Client` and `Server` wrapper exports (`pub use client::Client` and `pub use server::{Listener, Server}` in `rs/moq-tokio/src/lib.rs`) so calls like `server_config.init()?` (yielding `moq_tokio::Server`) and its `.listen().await` (yielding `moq_tokio::Listener`) do not collide or break: re-export non-colliding wire types (`Session`, `Driver`, `Version`, `Versions`, `reconnect::Restart`) from `moq-tokio`/`moq-uring`, and direct wire `Client`/`Server` builder callers to `moq_wire` or a distinct submodule (such as `moq_tokio::wire`).
3. Grep and update every `moq_net::{Client, Server, Session, Driver, Version, Versions, ALPNS, reconnect}` user across `rs/`, `bench/`, `test/`, and `doc/` (including intra-doc links in `moq-video`/`moq-audio`, test helpers in `moq-gst`/`moq-e2ee`/`moq-mux`/`moq-hls`/`moq-stats`, `bench/fanout/session`, `test/interop/clients/rust/`, and `doc/bin/relay/`).
4. Update `nix/Cargo.nix`, `rs/workspace-hack`, `doc/lib/rs/`, `sh/rs/select.sh` (`send-depth`, `no-async`, `net-fuzz` targeting `moq-wire` as appropriate), and write the breaking migration note in the PR's Impact section covering every moved type (`moq_net::{Session, Driver, Version, Versions, reconnect}` -> `moq_tokio::*` or `moq_wire::*`, and `moq_net::{Client, Server, ALPNS}` -> `moq_wire::*` or `moq_tokio::wire::*`).
5. Measure before and after warm incremental build CPU and wall time (through `mbx`) for a 1-line edit in `lite/publisher.rs` and verify `sh/rs/select.sh` selects only `moq-wire` and its ~6 dependents instead of all 41 crates.

Public API: breaking move of `Client`, `Server`, `Session`, `Driver`, `ALPNS`, `Version`, `Versions`, and wire setup/reconnect types from `moq-net` to `moq-wire` (`goaway`, `auth`, `transport`, and `route/` stay in `kixel-net` with `moq-net` re-exports; `moq-tokio` keeps its existing root `Client`/`Server` wrappers, re-exports non-colliding session types, and directs wire-builder callers to `moq_wire` or a distinct submodule); downstream crates naming moved `moq_net::*` types migrate accordingly. Wire: none.

## Required

- [Release cut](/quest/m3/release/cut.md) - `0.22.0` ships before this breaking crate split starts
- [Move moq-net's black-box unit tests into external test crates](/quest/m3/split-moq-net-tests.md) - moves black-box suites out of `moq-net`'s unit-test target before the wire code moves (the inline tests already live in their own files since [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872))
- [Single-session moq-net](/quest/m3/kixel-net/single-session.md) - extracts `kixel-net` below `moq-net` and decouples `Session` before moving MoQ wire/session engines up into `moq-wire`

## Related

- [Prune and consolidate rs/moq-net unit and integration tests](/quest/m4/prune-tests/moq-net.md) - complementary test-suite reduction
- [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) - sibling dev-loop optimization epic
