# [S] Bind MoqServer on construction with async MoqServer::listen

## Goal

Eliminate the unbound `Phase::Idle` and double-`listen()` runtime failure modes in `MoqServer` across `moq-ffi` and all language wrappers by replacing `MoqServer::new(config)` + `server.listen()` with a single async constructor `MoqServer::listen(config)` that returns an already-bound `MoqServer`. Once a caller holds a `MoqServer`, `local_addr()` and `cert_fingerprints()` are always synchronously available and `accept()` can never fail with `"not listening; call listen() first"`, mirroring Rust `moq-tokio`'s `Server` -> `Listener` separation and deleting ~150 lines of `Idle`/`Starting`/`Rollback`/`Stopping` state-machine glue.

Non-goals: adding multi-listener (`tcp`/`unix`) server support to `moq-ffi`, changing `MoqServerConfig` TLS fields (owned by [ffi-typed-tls-and-websocket-config.md](/quest/0.23/ffi-typed-tls-and-websocket-config.md)), or changing `rs/libmoq`.

## Plan

Decided 2026-12-28 (afk, /quest-afk):

- ✅ Replace `MoqServer::new(config)` + `async fn listen(&self) -> Result<String, MoqError>` with an async UniFFI constructor `#[uniffi::constructor] pub async fn listen(config: MoqServerConfig) -> Result<Arc<Self>, MoqError>` plus synchronous `pub fn local_addr(&self) -> String` and `pub fn cert_fingerprints(&self) -> Vec<String>`, keeping `accept()` and `cancel()`, while preserving immediate retry on the same port after a cancelled `listen` via an async process-local abandoned-bind settle list (rejected: keeping two-phase `new` + `listen` with runtime `"not listening"`/`"already listening"` errors; splitting into builder and listener objects; dropping the immediate-retry guarantee on cancelled `listen`).
- ✅ In the Python wrapper (`py/moq-rs/moq/server.py`), expose `await Server.listen(...)` (and/or `async with await Server.listen(...) as server:`, never an unbound `Server(...)` instance whose `.accept()` raises `RuntimeError("server not listening; use 'async with'")`), keeping `__aenter__`/`__aexit__` on the bound `Server` so `async with` automatically calls `close()` (rejected: preserving an unbound `Server.__init__` that still requires runtime state checks).

Steps:

1. **Core `moq-ffi` server lifecycle (`rs/moq-ffi/src/server.rs`, `rs/moq-ffi/src/server/lifecycle_tests.rs`, `rs/moq-ffi/src/test/server.rs`)**:
   - Replace `#[uniffi::constructor] pub fn new` + `pub async fn listen(&self)` with `#[uniffi::constructor] pub async fn listen(config: MoqServerConfig) -> Result<Arc<Self>, MoqError>` (matching `MoqVideoEncoder::open` and `MoqVideoDecoder::subscribe` async constructors already in `rs/moq-ffi/src/video.rs`).
   - Validate `config` via `Settings::new`, then asynchronously await any previously abandoned mid-bind `serve` shutdown receivers (stored in a small process-local `Mutex<Vec<tokio::sync::oneshot::Receiver<()>>>` and completed by `serve` right after `listener.close().await`) before binding, so an immediate retry on the same explicit port after a cancelled `listen` never races the previous socket close and never blocks inside `Drop`.
   - While `listen` awaits the bound address from `serve`, hold a non-blocking drop guard that, if `listen` is cancelled/dropped mid-bind, drops `stop` (instructing `serve` to close the listener immediately once `server.listen().await` finishes) and pushes the async shutdown receiver into the abandoned-bind list; disarm the guard once the bound address arrives and construct `MoqServer`.
   - Simplify `MoqServer`'s `Phase` to `Listening(Listening)` | `Cancelled(Background)` and delete `Phase::Idle`, `Phase::Starting`, `Idle`, `Stopping`, `Rollback`, and `not_listening()`.
   - Add synchronous `pub fn local_addr(&self) -> String` (immutable once bound) and make `pub fn cert_fingerprints(&self) -> Vec<String>` infallible (`Vec<String>` rather than `Result<Vec<String>, MoqError>` since the server is bound on construction, still returning the bound certificates even before cancel or documenting post-cancel behavior cleanly).
   - Update unit and lifecycle tests (`rs/moq-ffi/src/server/lifecycle_tests.rs`, `rs/moq-ffi/src/test/server.rs`, including adapting `server_listen_dropped_mid_start_rolls_back` to drop the first `MoqServer::listen(config)` future mid-bind and immediately retry `MoqServer::listen(config)` on the same port) and `rs/moq-ffi/MIGRATE.md`.
2. **Active wrappers (`py/`, `cpp/`, `c/`)**:
   - `py/moq-rs/moq/server.py`: replace two-phase `Server.__init__` + `_state: MoqServer | _Listening | None` with an async factory `await Server.listen(...)` returning a bound `Server` with synchronous `local_addr` / `cert_fingerprints` properties and `async with` closing support; update `py/moq-rs/tests/test_server.py`, `rs/moq-ffi/examples/server_smoke.py`, and `doc/lib/py/`.
   - `cpp/moq/` and `c/moq/`: regenerate bindings, update C/C++ server tests and examples (`doc/lib/cpp/`, `doc/lib/c/`).
3. **Maintenance-only wrappers (`go/`, `swift/`, `kt/`)**:
   - Update `go/wrapper/server.go`, `swift/Sources/Moq/Server.swift`, `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Server.kt`, and each wrapper's `MIGRATE.md` to compile against `MoqServer::listen` + `local_addr()`.
4. **Verification**:
   - Mark PR title `!` and document migration in PR `## Impact` (for `MIGRATE.md`).
   - Run `just check`, `just test rs moq-ffi`, `just py test`, C/C++ checks/tests, `just test interop --all`, and `just ci`.

Public API: breaking in `moq-ffi` and all language wrappers (`MoqServer::new` + `listen(&self)` replaced by async constructor `MoqServer::listen(config)`, `local_addr()`, infallible `cert_fingerprints()`). Wire: none.

## Related

- [Replace flat TLS and WebSocket config records with typed enums in moq-ffi](/quest/0.23/ffi-typed-tls-and-websocket-config.md) - sibling `moq-ffi` config cleanup
- [Split arrival-order and start-order track consumers in moq-ffi](/quest/0.23/ffi-split-ordered-track-consumer.md) - sibling `moq-ffi` runtime-trap removal
