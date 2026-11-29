# [L] Move wire protocols and sessions out of moq-net into moq-wire

## Goal

Keep `moq-net` as the transport-agnostic pub/sub data model (`origin`, `broadcast`, `track`, `group`, `frame`, `announce`, `cache`, `time`, `bandwidth`, `stats`, `transport` traits) and move the wire/session engines (`lite/`, `ietf/`, `route/`, `Client`, `Server`, `Driver`, `Session`) up into a new `moq-wire` crate depended on by `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, and `libmoq`. Editing wire or routing code then rebuilds ~6 crates instead of cascading across all 41 workspace crates, while customers using `moq-net` + `moq-tokio` (and all ~25 media/mux/gateway crates) keep their exact `moq-net` imports untouched.

Non-goals: forcing application users of `moq-tokio` to import an extra crate; changing wire behavior or runtime semantics; delaying the `0.22.0` cut (joins `m3` so the `0.22.0` cut sorts this API break into the next cycle's `m2` API-break phase).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- `moq-net` split: ✅ keep `moq-net` as the data model and move wire/session (`lite/`, `ietf/`, `route/`, `Client`, `Server`, `Driver`, `Session`) up into `moq-wire` behind `moq-tokio` and `moq-uring` (rejected: extracting `moq-api` below `moq-net` with re-exports; 5-crate split `model`/`lite`/`ietf`/`route`/`moq-net`; keeping `moq-net` as one crate).

Baseline (2026-11-28 workspace import audit):

- ~25 workspace crates (`hang`, `moq-mux`, `moq-video`, `moq-audio`, `moq-transcode`, `moq-hls`, `moq-archive`, `moq-json`, `moq-e2ee`, `moq-loc`, `moq-rtmp`, `moq-rtsp`, `moq-srt`, `moq-webrtc`, `moq-gst`, `moq-bench`, `moq-boy`, `qmux`, etc.) depend on `moq-net` in production code solely for the data model (`origin`, `broadcast`, `track`, `group`, `frame`, `announce`, `time`, `bandwidth`, `Error`, `varint`).
- Only ~6 crates (`moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, `libmoq`) drive wire sessions (`Client`, `Server`, `Driver`, `Session`), plus `#[cfg(test)]` helpers in `moq-audio`, `moq-hls`, `moq-mux`, and `moq-stats`.
- Splitting after [split-moq-net-tests](/quest/m3/split-moq-net-tests.md) keeps the 240k LOC of inline tests out of the move and leaves both `moq-net` and `moq-wire` compact.

Approach:

1. Create `rs/moq-wire` (published on crates.io in lockstep with `moq-net` via `release-plz`), moving `lite/`, `ietf/`, `route/`, `client.rs`, `server.rs`, `session.rs`, `driver.rs`, `discovery.rs`, `goaway.rs`, and wire `coding/` into it, depending on `moq-net`.
2. Keep `moq-net` as the clean data-model crate (and `moq-net/async` for async model wrappers only). Update `moq-tokio`, `moq-uring`, `moq-relay`, `moq-cli`, `moq-ffi`, `libmoq`, and any test-only `Client`/`Server` dev-dependencies (`moq-audio`, `moq-hls`, `moq-mux`, `moq-stats`) to import session drivers from `moq-wire`.
3. Update `nix/Cargo.nix`, `rs/workspace-hack`, `doc/lib/rs/`, `sh/rs/select.sh` (`send-depth`, `no-async`, `net-fuzz` targeting `moq-wire` as appropriate), and add the breaking migration note to the PR's Impact section for direct `moq_net::{Client, Server, Session, Driver}` callers.
4. Measure before and after warm incremental build CPU and wall time (through `mbx`) for a 1-line edit in `lite/publisher.rs` and verify `sh/rs/select.sh` selects only `moq-wire` and its ~6 dependents instead of all 41 crates.

Public API: breaking move of `Client`, `Server`, `Session`, `Driver`, `ALPNS`, `Version`, `Versions`, and wire setup/goaway types from `moq-net` to `moq-wire` (customers on `moq-tokio` + `moq-net` are unaffected unless they called `moq_net::Client`/`Server` directly). Wire: none.

## Required

- [Split moq-net unit tests out of rs/moq-net/src](/quest/m3/split-moq-net-tests.md) - extract the 240k LOC of inline unit tests first so moving wire/session code is clean

## Related

- [Prune and consolidate rs/moq-net unit and integration tests](/quest/m4/prune-tests/moq-net.md) - complementary test-suite reduction
- [Audit and simplify niche features in moq-net's model](/quest/m4/simplify-net-model.md) - complementary model simplification
- [Local dev-loop and build speed](/quest/m4/dev-loops/README.md) - sibling dev-loop optimization epic
