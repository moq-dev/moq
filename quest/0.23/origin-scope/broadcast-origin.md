# [M] Require an origin to create broadcasts (origin::Producer::create_broadcast)

## Goal

Make every `broadcast::Producer` belong to an `origin` in `0.23`: add zero-argument `origin::Producer::create_broadcast(&self) -> broadcast::Producer` for minting unrouted broadcasts tied to an origin's `cache::Pool` (for `origin::Request::serve`, `origin::Unlisted::new`, in-process pipelines, and tests), remove public standalone constructors `broadcast::Info::new()`, `broadcast::Info::produce()`, `broadcast::Info::default()`, and `broadcast::Producer::new()`, make `broadcast::Info::identity` non-optional (`Identity`), and migrate all in-repo callers.

Non-goals: changing `origin::Producer::route()` (which remains the API for path-routed broadcasts), updating hand-written `js/net` (retired in `0.23` by [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), or updating external downstream repos in this PR.

## Plan

Settled decisions (2026-12-19, maintainer, `/quest-plan` on [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557)):

- ✅ Require broadcasts to be created through an `origin` in `0.23` (`phase = "breaking"`), aligning broadcast ownership with `cache::Pool`, stats/edge accounting, and `origin`-based authorization (rejected: keeping standalone `broadcast::Info::produce()` / `broadcast::Producer::new()`).
- ✅ Add zero-argument `origin::Producer::create_broadcast(&self) -> broadcast::Producer` for unrouted broadcasts (no metadata argument, since `moq-transport` carries no broadcast-level metadata and all `broadcast::Info` fields are origin-inherited or route-stamped) rather than forcing `origin::Producer::route()` everywhere, so `Request::serve`, `Unlisted::new`, in-process pipelines, and unit tests can mint a broadcast inheriting the origin's `cache::Pool` without inserting a dummy route-table entry (rejected: optional/builder metadata arg on `create_broadcast()`, `route()` + `Request::produce()` only, `#[cfg(test)]`-only standalone constructor).
- ✅ Keep read-only `broadcast::Info` on `broadcast::Consumer::info()` / `Producer::info()` and make `broadcast::Info::identity` non-optional (`Identity`, minted at creation and overridden by the serving route on `origin::Consumer` resolution), while keeping `broadcast::Consumer::incarnation() -> Option<Incarnation>` as the routed-vs-unrouted check (rejected: deleting public `broadcast::Info`, keeping `Option<Identity>`, moving `path`/`identity` off `broadcast` onto `origin` lookup return values).

Implementation guidance:

1. **`moq-net` API (`rs/moq-net/src/model/origin.rs`, `rs/moq-net/src/model/broadcast.rs`)**:
   - Add `pub fn create_broadcast(&self) -> broadcast::Producer` on `origin::Producer`, inheriting `self.pool`, `self.cache_duration`, `self.frames`, and `self.edges.clone().with_link(self.link)` from the origin and minting a fresh `Identity`, with no route-table registration.
   - Change `broadcast::Info::new`, `broadcast::Info::produce`, and `broadcast::Producer::new` from `pub` to `pub(crate)` and remove `impl Default for broadcast::Info` from the public API (making `broadcast::Info` read-only via `Consumer::info()` / `Producer::info()`).
   - Change `broadcast::Info::identity` from `Option<Identity>` to `Identity`, keeping `broadcast::Consumer::incarnation() -> Option<Incarnation>` (gated by `self.epoch`, returning `Some` for origin-resolved handles and `None` for unrouted/direct handles such as `create_broadcast()`, `Route::broadcast().consume()`, and `Session::consume_broadcast()`). Switch origin-resolution guards that distinguish routed vs. unrouted/direct broadcasts (`rs/moq-mux/src/source.rs:794` and `rs/moq-hls/src/export/mod.rs:321`) to `broadcast.incarnation().is_none()` instead of deleting them, and simplify direct `broadcast.info().identity` readers (`moq-hls`, `moq-mux`, `moq-webrtc`, `moq-gst`, `moq-cli`, `moq-rtmp`, `moq-relay`, `hang`) to use non-optional `Identity`.
   - Ensure creating an unrouted broadcast for local pipelines and tests is lightweight: confirm `create_broadcast()` does not require polling an `origin::Driver` (only `cache::Pool` expiry driving when a pool expiry is configured), and provide a clean `origin::Producer` constructor if needed so tests and pipelines do not leak background driver tasks.

2. **Migrate in-repo callers**:
   - Replace `broadcast::Info::new().produce()`, `broadcast::Info::default().produce()`, and `broadcast::Producer::new(...)` across `rs/moq-net` (tests/benches/examples), `rs/moq-stats`, `rs/moq-transcode`, `rs/moq-json`, `rs/moq-relay`, `rs/moq-mux`, `rs/moq-cli`, and `rs/hang` with `origin::Producer::create_broadcast()` (or `origin::Producer::route()` where the broadcast is published onto an origin).
   - In `rs/moq-ffi/src/producer.rs`, keep `MoqBroadcastProducer::new()`'s `#[uniffi::constructor]` binding signature unchanged (preserving Python, Swift, Go, and Kotlin SDKs without breaking bindings) by minting the broadcast from an internal `origin::Producer` via `create_broadcast()` and keeping its `PoolDriver` driving cache collection until close.

3. **Migration notes & verification**:
   - Document the breaking removal of `broadcast::Info::new()` / `produce()` / `Default` and `broadcast::Producer::new()`, the `broadcast::Info::identity: Identity` change, and the zero-arg `origin::Producer::create_broadcast()` replacement in `MIGRATE.md` and PR `## Impact`, noting affected downstreams (`moq-dev/studio`, `kixel-ai/kixel.ai`, `kixel-ai/code`, `moq-dev/moq.pro`, `kixel-ai/rust2`).
   - Run `just check` across the Rust workspace.

Public API: breaking in `moq-net` (zero-arg `origin::Producer::create_broadcast()` added; `broadcast::Info::new()`, `Info::produce()`, `Info::default()`, and `broadcast::Producer::new()` removed from public API; `broadcast::Info::identity` changed from `Option<Identity>` to `Identity`). Wire: none.

## Related

- [moq-dev/moq#12557](https://github.com/moq-dev/moq/issues/12557) - parent motivation for making `origin` the single authority and ownership boundary
- [Dynamic revocable origin::Scope in moq-net model](/quest/0.23/origin-scope/model.md) - dynamic scoping on `origin` handles
- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - session/relay auth unification
