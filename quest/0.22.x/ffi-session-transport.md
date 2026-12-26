# [S] Expose MoqSession::transport() across moq-ffi and all retained bindings

## Goal

Add `MoqSession::transport() -> Option<MoqTransport>` in `rs/moq-ffi` and mirror it across all retained bindings (Python, Go, Swift, Kotlin, C++, C), so binding consumers can query the active negotiated transport (WebTransport, raw QUIC, WebSocket, TCP, TLS, Unix) directly instead of guessing it from the URL scheme.

Non-goals: adding fine-grained FFI error categories (`MoqErrorCategory` was dropped because downstream `moq-dev/obs` is retiring `moq-error.h` to display `moq::Error::to_string()` verbatim per `AGENTS.md`'s "Never match on errors"), or changing `MoqTransport` variants.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Add `MoqSession::transport()` in `0.22.x` across `moq-ffi` and all retained bindings, and drop fine-grained `MoqErrorCategory` (aligned with `moq-dev/obs`'s `thin-moq-dock` decision to delete `moq-error.h` and `AGENTS.md`'s no-error-matching rule) (rejected: additive `moq_error_category`; adding fine-grained categories to `MoqError`).

Verified state on `main` (`7ae570519b`):
- `rs/moq-tokio/src/connection.rs:1953`: `moq_tokio::Connection::transport(&self) -> Option<crate::Transport>` already exists and returns `None` while disconnected/reconnecting and `Some(transport)` while connected.
- `rs/moq-ffi/src/server.rs:658`: `MoqRequest::transport(&self) -> MoqTransport` already exists (along with the `MoqTransport` UniFFI enum and `From<moq_tokio::Transport>` conversion).
- `rs/moq-ffi/src/session.rs:1005-1035`: `MoqSession` wraps `Inner::Connection(moq_tokio::Connection)` for clients and `Inner::Session(Accepted { session })` for server-accepted sessions, but does not expose `transport()` yet (`Accepted` does not yet retain `transport: MoqTransport` from `MoqRequest::accept`).

Implementation guidance:
- **`rs/moq-ffi/src/session.rs` & `rs/moq-ffi/src/server.rs`**:
  - Store `transport: MoqTransport` on `Accepted` when `MoqRequest::accept` constructs `MoqSession::accepted(...)`.
  - Expose `pub fn transport(&self) -> Option<MoqTransport>` on `MoqSession` (`#[uniffi::export]`):
    - `Inner::Connection(connection)` returns `connection.transport().map(MoqTransport::from)` (`None` while disconnected/reconnecting, `Some(...)` once connected).
    - `Inner::Session(accepted)` returns `Some(accepted.transport)` while open (or `None` once closed, matching `Connection::transport()`; document the exact closed behavior cleanly).
- **Retained bindings (cross-package sync per `AGENTS.md`)**:
  - Update ergonomic wrappers, type definitions, and docs in:
    - Python (`py/moq-rs/`, `py/moq-ffi/`)
    - Go (`go/wrapper/`)
    - Swift (`swift/`)
    - Kotlin (`kt/`)
    - C++ (`cpp/moq/`)
    - C (`c/moq/`)
  - Verify `just api-diff --deny` and run `just test interop --all`.
- **Tests**:
  - Add unit/integration tests in `rs/moq-ffi/src/test.rs` verifying `MoqSession::transport()` returns the actual negotiated transport (including when WebTransport falls back to WebSocket and on server-accepted sessions) and returns `None` when disconnected/closed.
  - Cover the wrapper method in binding test suites.
- **Downstream follow-up**:
  - Once released, `moq-dev/obs` (`plugin/src/moq-output.cpp`) can delete its URL-scheme guessing helper (`DialSchemeLabel`) and report `session.transport()` directly.

Public API: additive (`MoqSession::transport() -> Option<MoqTransport>` across `moq-ffi` and Python, Go, Swift, Kotlin, C++, and C bindings). Wire: none.

## Related

- [moq-ffi MoqError variants for refused connects and invalid local writes](/quest/0.23/ffi-refused-error.md) - `0.23` FFI error surface updates (kept separate from dropped `MoqErrorCategory`)
- [Design moq-tokio Connection live-state monitoring and explicit redial](/quest/0.23/tokio-connection-monitor-live-spike.md) - `0.23` connection state observation
