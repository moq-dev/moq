# [M] Native moq-tokio QUIC connection migration

## Goal

A native `moq-tokio` client keeps its live QUIC session across a local address
change with no redial, verified by test first and backed by a minimal
endpoint-level migration API only if the default wildcard socket leaves a real
gap.

Boundaries and non-goals:

- Keep `version.json` `phase = "additive"` (`just api-diff --deny` passes) and
  make zero wire changes.
- Keep OS interface discovery and route watching strictly out of `moq-tokio`
  ("Mechanism here, policy in the application", matching
  [quic-multipath](/quest/0.23/quic-multipath/README.md)).
- Do not place socket rebinding on a single `Connection`, where it would
  silently move sibling connections sharing the same endpoint.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of
[moq-dev/moq#13807](https://github.com/moq-dev/moq/issues/13807)):

- ✅ Verify first whether the default wildcard socket already migrates without
  new API; if a real gap exists, expose simple endpoint migration with no
  interface watching (rejected: relying only on `quic-multipath`, or closing
  without testing).

### 1. Verify default wildcard socket behavior first (attack the premise)

`moq-tokio` already binds a wildcard socket `[::]:0` by default
(`rs/moq-tokio/src/connect.rs:157-159, 595`), and `kuic` enables server
migration by default (`rs/kuic/src/config/server/mod.rs:39-43, 122`). Meanwhile,
the benchmark adapter in `moq-dev/bench`
(`adapters/voice-moq-native/src/caller.rs:25-93`) binds a specific local IP,
which prevents OS-level source-address mobility on that socket and may be
causing its own migration failure.

Before designing or exposing any new public API:

- Write a test exercising a live `moq-tokio::Client` QUIC session on the
  default wildcard bind through a local address / path change (for example,
  re-mapping the client's source address or moving the client's local address
  without tearing down the connection) and check whether:
  1. The session survives seamlessly without redialing (passive NAT rebind vs
     active local IP change where the old address disappears or the kernel
     returns `EADDRNOTAVAIL` / `EINVAL` on a stale route).
  2. `kuic`'s active migration hook
     `Connection::local_address_changed`
     (`rs/kuic/src/connection/mod.rs:5391-5407`, forwarded at
     `rs/kuic/src/connection/forward.rs:684`) is needed to rotate the remote CID
     (when retire queue room allows), queue an immediate PING, and wake transmit
     instead of stalling until PTO/idle timeout, and whether leaving the
     client's existing congestion/RTT state intact (which
     `local_address_changed` does, without sending `PATH_CHALLENGE`) is
     acceptable. Note that `remote_address_follows_migration`
     (`rs/moq-tokio/src/quic/driver/tests.rs:1453`) already covers `rebind`
     between loopback ports.
- If the default wildcard socket already migrates cleanly for all real
  scenarios (meaning the failure was solely `voice-moq-native` binding a
  specific IP), keep the regression test in `moq-tokio`, add no unnecessary
  public API, and file a follow-up issue in `moq-dev/bench` to stop pinning a
  specific bind IP in `adapters/voice-moq-native/src/caller.rs`.

### 2. Expose simple endpoint-level migration (only if Step 1 confirms a real gap)

If Step 1 shows a real gap on local address change (e.g., kernel socket stays
bound to a stale address/port or `kuic` needs active `local_address_changed()`):

- **Promote and harden `Endpoint::rebind`** (`rs/moq-tokio/src/quic/driver/endpoint.rs:237-268`)
  and `ConnectionEvent::Rebind` (`rs/moq-tokio/src/quic/driver/connection.rs:1003`):
  - Remove `#[cfg(test)]` from `Endpoint::rebind` and `ConnectionEvent::Rebind`
    (which already calls `self.inner.local_address_changed()` on every active
    connection on the endpoint).
  - **Closed-endpoint safety**: the current test-only `Endpoint::rebind` warns
    that calling it on a closed endpoint binds a port nothing reads
    (`endpoint.rs:241-242`). Check `is_running()` under `state.lock()` before
    swapping (and before binding a new socket if taking a `SocketAddr`),
    returning an error without leaking an unread socket if the endpoint is
    already closed or closing.
  - Retain the previous socket on bind/rebind failure so live connections are
    not disrupted by a failed migration call.
- **Place the public API on `moq_tokio::Client` (endpoint owner), never on
  `Connection`**:
  - `moq_tokio::Client` owns `quic::Client` (`rs/moq-tokio/src/client.rs:351`,
    `rs/moq-tokio/src/quic/backend.rs:317-324`), which owns the shared
    `driver::Endpoint` (and weak handles to any reconnect-replaced endpoints in
    `endpoints: Arc<Mutex<Endpoints>>`).
  - Expose a minimal additive method on `moq_tokio::Client` (e.g.
    `Client::rebind(&self, bind: SocketAddr) -> Result<()>` or
    `Client::migrate(&self, socket: ...)`, taking the new bind address or
    bound UDP socket, and returning a clear error for `Dialer`-backed or
    non-QUIC clients that own no UDP endpoint). Document clearly that it moves
    every active QUIC connection on this `Client`'s endpoint.
  - Also rebind any live reconnect-replaced endpoints tracked in
    `quic::backend::Client::endpoints`, skipping expired/closed ones cleanly,
    and update the shared reconnect `Bind` configuration across client clones
    when migration succeeds (moving `bind` into shared state alongside
    `endpoints`) so a later failed dial calling `fresh_port()` binds the
    migrated address rather than the old disappeared IP.
  - Keep OS interface/link watching out of `moq-tokio`: callers detect network
    changes and invoke the migration method.

### 3. Tests, downstream follow-up, and verification

- Add automated tests in `rs/moq-tokio/` verifying:
  - Active QUIC session continues carrying MoQ streams/media across migration
    with no redial (same session/connection stays live).
  - If endpoint rebind is exposed: calling it on a closed `Client`/endpoint
    returns an error without binding an unread port, calling it on a
    `Dialer`/non-QUIC client errors cleanly, and migrating from a concrete
    ephemeral address followed by a failed dial and `fresh_port()` retry uses
    the migrated bind rather than attempting to rebind the old IP.
- File a follow-up issue in `moq-dev/bench` to update
  `adapters/voice-moq-native/src/caller.rs` (drop fixed-IP bind and/or call the
  new `moq_tokio::Client` migration method) if applicable.
- Run `just api-diff --deny` and `just ci`.

Public API: none if Step 1 proves wildcard sockets already migrate cleanly; otherwise one additive endpoint-level migration method on `moq_tokio::Client`. Wire: none.

## Closes

- [#13807](https://github.com/moq-dev/moq/issues/13807)

## Related

- [QUIC multipath](/quest/0.23/quic-multipath/README.md) - multi-path bonding and failover; shares the "mechanism here, policy in the application" boundary
