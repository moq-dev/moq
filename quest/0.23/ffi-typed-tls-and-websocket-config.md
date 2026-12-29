# [M] Replace flat TLS and WebSocket config records with typed enums in moq-ffi

## Goal

Eliminate contradictory TLS and WebSocket configurations across `moq-ffi` and all language bindings by replacing the flat records `MoqClientTls`, `MoqServerTls`, and `MoqWebSocketConfig` with typed UniFFI enums and paired cert/key records matching Rust `moq-crypto` and `#14827`'s enum pattern (`MoqSessionOrigins`, `MoqBound`, `MoqReconnectMode`). Callers and agents can no longer combine `insecure: true` with `roots` or `fingerprints`, omit one half of an mTLS cert/key pair, pass mismatched `cert`/`key` array lengths on a server, construct an empty `MoqServerTls` that always fails at bind time, or set a WebSocket fallback `delay` while `enabled` is `false`.

Non-goals: exposing `moq_crypto::tls::Listen`'s programmatic Rust `resolver` or in-memory `Identity` hooks in `moq-ffi`, adding server mTLS client-auth configuration to `MoqServerConfig`, or modifying `rs/libmoq` (frozen until [c-retire](/quest/parked/c-retire.md)).

## Plan

Decided 2026-12-28 (afk, /quest-afk):

- ✅ Model `MoqClientTls.trust` as a 4-variant enum `MoqClientTrust` (`System`, `Roots { roots, system }`, `Fingerprints { hashes }`, `Insecure`) and pair mTLS credentials as `identity: Option<MoqTlsKeyPair>` (`MoqTlsKeyPair { cert, key }`), mirroring `moq_crypto::tls::Connect` 1:1 (rejected: keeping flat optional fields with runtime conflict checks; keeping separate `cert`/`key` options).
- ✅ Model `MoqServerTls` as a 2-variant enum (`Files { certs: Vec<MoqTlsKeyPair> }`, `Generate { hostnames: Vec<String> }`) reusing `MoqTlsKeyPair`, removing the empty-default `MoqServerTls` that always fails with `NoCertSource` and eliminating parallel `cert`/`key` array mismatches (rejected: keeping `struct MoqServerTls { certs, generate }` where the default is invalid; adding a third combined variant before any FFI caller needs both PEM files and generated self-signed certs on one server).
- ✅ Model `MoqWebSocketConfig` as `Enabled { delay: Option<Duration> } | Disabled` (default `Enabled { delay: None }`), mirroring `MoqReconnectMode` so disabled-with-delay is unrepresentable (rejected: keeping `{ enabled: Option<bool>, delay: Option<Duration> }` with a runtime error).
- ✅ Update active wrappers (`py/moq-rs`, `cpp/moq`, `c/moq`) idiomatically and keep maintenance-only wrappers (`go/`, `swift/`, `kt/`) compile-compatible per `AGENTS.md`, adding C++ enum default helpers in `cpp/moq/include/moq/moq.hpp` mirroring `default_bound()`/`default_origins()`.

Steps:

1. **Core `moq-ffi` types & conversions (`rs/moq-ffi/src/session.rs`, `rs/moq-ffi/src/server.rs`)**:
   - Introduce `#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)] pub struct MoqTlsKeyPair { pub cert: String, pub key: String }`.
   - Replace flat `MoqClientTls` with `MoqClientTrust` (`System`, `Roots { roots: Vec<String>, system: bool }`, `Fingerprints { hashes: Vec<String> }`, `Insecure`) and `MoqClientTls { trust: MoqClientTrust, identity: Option<MoqTlsKeyPair>, host_name: Option<String> }` (dropping `#[uniffi(default)]` on `MoqClientConfig::tls` since UniFFI records containing enums omit field defaults, while `moq_client_defaults()` remains the complete default builder). Still fail closed on empty `Roots.roots` or empty `Fingerprints.hashes` in `MoqClient::new`.
   - Replace flat `MoqServerTls` (`cert`, `key`, `generate`) with `#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)] pub enum MoqServerTls { Files { certs: Vec<MoqTlsKeyPair> }, Generate { hostnames: Vec<String> } }` (dropping `Default` on `MoqServerTls` and `MoqServerConfig` if needed so callers must pick a certificate source; fail closed on empty `certs` or empty `hostnames` in `Settings::new`).
   - Replace flat `MoqWebSocketConfig` with `#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)] pub enum MoqWebSocketConfig { Enabled { delay: Option<Duration> }, Disabled }` (with `Default` = `Enabled { delay: None }`, dropping `#[uniffi(default)]` on `MoqClientConfig::websocket`).
   - Update `moq_client_defaults()`, `rs/moq-ffi/src/test/{config,connection,server,auth,rung,mod}.rs`, and `rs/moq-ffi/MIGRATE.md`.
2. **Active wrappers (`py/`, `cpp/`, `c/`)**:
   - `py/moq-rs/moq/` (`_records.py`, `client.py`, `server.py`, `__init__.py`, `tests/`, `rs/moq-ffi/examples/server_smoke.py`, `doc/lib/py/`): mirror the typed enums/records (`ClientTrust`, `TlsKeyPair`, `ServerTls`, `WebSocketConfig`) or Pythonic typed union inputs so contradictory options are rejected by both static type checkers (`mypy`/`pyright`) and runtime construction.
   - `cpp/moq/include/moq/moq.hpp` and C++ tests/docs (`doc/lib/cpp/`): add `default_client_tls()`, `default_websocket()`, and update `server_defaults(ServerTls tls)` (taking required `ServerTls` instead of an invalid empty default).
   - `c/moq/`: regenerate C bindings/headers and update C tests and `doc/lib/c/`.
3. **Maintenance-only wrappers (`go/`, `swift/`, `kt/`)**:
   - Update `go/wrapper/{client,server}.go`, `swift/Sources/Moq/`, `kt/moq/`, and each wrapper's `MIGRATE.md` for compile compatibility with the regenerated UniFFI bindings.
4. **Verification**:
   - Mark PR title `!` and document breaking record/enum changes in PR `## Impact` (for `MIGRATE.md`).
   - Run `just check`, `just test rs moq-ffi`, `just py test`, C/C++ wrapper checks/tests, `just test interop --all`, and `just ci`.

Public API: breaking in `moq-ffi` and all language wrappers (`MoqClientTls`, `MoqClientTrust`, `MoqTlsKeyPair`, `MoqServerTls`, `MoqWebSocketConfig`, `MoqClientConfig`, `MoqServerConfig`). Wire: none.

## Related

- [Bind MoqServer on construction with async MoqServer::listen](/quest/0.23/ffi-server-bind-on-listen.md) - sibling `moq-ffi` server lifecycle anti-misuse cleanup
- [Split arrival-order and start-order track consumers in moq-ffi](/quest/0.23/ffi-split-ordered-track-consumer.md) - sibling `moq-ffi` runtime-trap removal
- [Polish FFI wrapper ergonomics, Swift macOS floor, and Python wheel coverage](/quest/0.24/ffi-wrapper-ergonomics-and-packaging.md) - additive follow-up ergonomics in `0.24`
