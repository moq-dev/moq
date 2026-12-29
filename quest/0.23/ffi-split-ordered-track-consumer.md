# [S] Split arrival-order and start-order track consumers in moq-ffi

## Goal

Eliminate `MoqTrackConsumer`'s lazy cursor-commitment state machine (`Cursor::Uncommitted` / `MoqError::AlreadyCommitted`) by splitting arrival-order and start-order track reads into two distinct FFI handle types chosen at subscribe/consume time: `MoqTrackConsumer` (arrival-order `recv_group` only) and `MoqOrderedTrackConsumer` (start-order `next_group` and `read_frame` only). Mixing arrival-order and start-order reads on one subscription becomes a compile-time / static-typecheck error across Python, C++, C, Swift, Kotlin, and Go, matching Rust `moq-net`'s `Subscriber` vs `Ordered` compile-time guarantee.

Non-goals: removing `MoqError::AlreadyCommitted` from `MoqGroupConsumer::take` (still required while `MoqMediaGroupConsumer::new` borrows `&MoqGroupConsumer` to consume it), changing `moq-net`'s own `Subscriber::ordered` API, or changing `rs/libmoq`.

## Plan

Decided 2026-12-28 (afk, /quest-afk):

- ✅ Choose the cursor mode at subscribe/consume time via distinct methods (`subscribe_track` -> `MoqTrackConsumer`, `subscribe_track_ordered` -> `MoqOrderedTrackConsumer`; `MoqTrackProducer::consume` -> `MoqTrackConsumer`, `MoqTrackProducer::consume_ordered` -> `MoqOrderedTrackConsumer`) rather than converting an existing handle via an FFI method (rejected: an `into_ordered(&self)` method on `MoqTrackConsumer`, which cannot consume `self` across UniFFI and would merely move `AlreadyCommitted` from read time to conversion time; keeping both cursors on one object with runtime `AlreadyCommitted`).
- ✅ Keep `MoqTrackConsumer` as the arrival-order handle (`recv_group`) and name the start-order handle `MoqOrderedTrackConsumer` (`next_group`, `read_frame`), preserving the existing common subscription method name `subscribe_track` while making start-order opt-in explicit and mirrored as `TrackConsumer` / `OrderedTrackConsumer` in Python and `TrackConsumer` / `OrderedTrackConsumer` in C++ (rejected: renaming `MoqTrackConsumer` to `MoqArrivalTrackConsumer`, which adds churn without clarifying the default).

Steps:

1. **Core `moq-ffi` track consumers (`rs/moq-ffi/src/consumer.rs`, `rs/moq-ffi/src/producer.rs`)**:
   - Delete `enum Cursor` (`Uncommitted`, `Arrival`, `Ordered`, `Converting`) and remove `next_group` / `read_frame` from `MoqTrackConsumer`, leaving `MoqTrackConsumer` purely arrival-order (`recv_group`, `info`, `update`, `refresh`, `cancel`).
   - Add `#[derive(uniffi::Object)] pub struct MoqOrderedTrackConsumer` holding `OrderedCursor` (`moq_net::track::Ordered` + pending group for cancel-safe `read_frame`) and `Join`, exposing `next_group`, `read_frame`, `info`, `update`, `refresh`, and `cancel`.
   - Add `MoqBroadcastConsumer::subscribe_track_ordered(name, subscription)` and `MoqTrackProducer::consume_ordered(subscription)` returning `Result<Arc<MoqOrderedTrackConsumer>, MoqError>`.
   - Update `rs/moq-ffi/src/test/{raw_tracks,concurrent_reads,close,demand,follow,media}.rs` (replacing the track-level `AlreadyCommitted` tests with coverage of both consumer types while preserving the `MoqGroupConsumer` `AlreadyCommitted` test) and `rs/moq-ffi/MIGRATE.md`.
2. **Active wrappers (`py/`, `cpp/`, `c/`)**:
   - `py/moq-rs/moq/subscribe.py`, `py/moq-rs/moq/publish.py`, `py/moq-rs/moq/__init__.py`: split `TrackConsumer` (`recv_group` / `groups()`) and `OrderedTrackConsumer` (`next_group`, `read_frame`), add `subscribe_track_ordered` and `consume_ordered`, update `py/moq-rs/tests/` and `doc/lib/py/`.
   - `cpp/moq/` and `c/moq/`: regenerate bindings, update C/C++ tests and `doc/lib/cpp/`, `doc/lib/c/`.
3. **Maintenance-only wrappers (`go/`, `swift/`, `kt/`)**:
   - Update `go/wrapper/subscribe.go`, `swift/Sources/Moq/Track.swift`, `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Aliases.kt`, and wrapper `MIGRATE.md` files for compile compatibility.
4. **Verification**:
   - Mark PR title `!` and document migration in PR `## Impact` (for `MIGRATE.md`).
   - Run `just check`, `just test rs moq-ffi`, `just py test`, C/C++ checks/tests, `just test interop --all`, and `just ci`.

Public API: breaking in `moq-ffi` and all language wrappers (removes `next_group` and `read_frame` from `MoqTrackConsumer`; adds `MoqOrderedTrackConsumer`, `subscribe_track_ordered`, and `consume_ordered`). Wire: none.

## Related

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - keeps single-range `Subscription` and updates `moq-ffi` alongside the Rattle core cutover
- [Replace flat TLS and WebSocket config records with typed enums in moq-ffi](/quest/0.23/ffi-typed-tls-and-websocket-config.md) - sibling `moq-ffi` anti-misuse cleanup
- [Bind MoqServer on construction with async MoqServer::listen](/quest/0.23/ffi-server-bind-on-listen.md) - sibling `moq-ffi` lifecycle cleanup
