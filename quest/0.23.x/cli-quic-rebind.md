# [S] Automatic QUIC migration (Client::rebind) in moq CLI on address change

## Goal

Stock `moq` CLI (`rs/moq-cli`) automatically migrates live QUIC `--connect` sessions via `moq_tokio::Client::rebind` when a local interface address changes or rotates on Linux (event-driven over `NETLINK_ROUTE`, zero polling, default-on with no new CLI flags), keeping broadcasts live across local address changes without redialing and unblocking retirement of `moq-dev/bench`'s custom `adapters/voice-moq-native`.

Non-goals: detecting a NAT mapping change upstream of the host (the local socket is unchanged, so QUIC path migration covers it); polling or timer loops (per `AGENTS.md`); adding a public OS network-watcher API to `moq-tokio`; migrating WebSocket/TCP/UDS sessions (which `Client::rebind` ignores) or server-listener cluster dials (`moq_tokio::quic::Dialer`, where `Client::rebind` is refused); macOS/Windows OS route watchers (can follow later behind the same platform module).

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` bench gaps to `0.23.x`): ✅ add an automatic, event-driven `NETLINK_ROUTE` address watcher in `moq-cli` on Linux (default-on for QUIC `--connect` clients using existing `linux-raw-sys` `netlink` + `tokio::io::unix::AsyncFd`, zero polling and zero new flags) (rejected: placing the OS network watcher inside `moq-tokio` with new public API; adding a signal-only `SIGHUP` trigger requiring an external supervisor/harness).

### Code context

- `rs/moq-cli/src/main.rs:737-783` (`spawn_moq`) builds the `--connect` `moq_tokio::Client` (from `moq.client.bind`, `Option<SocketAddr>`) and retains it in `Attached.client`.
- `moq_tokio::Client::rebind(&self, bind: SocketAddr)` (`rs/moq-tokio/src/client.rs:637-638`, `rs/moq-tokio/src/quic/backend.rs:705-734`) moves all live QUIC connections and future redials to a new UDP socket and immediately notifies peers; `connect::Config::bind` (`rs/moq-tokio/src/connect.rs:395-405`) promises that a configured nonzero port never changes.
- `rs/moq-video/src/gpu/uevent.rs` establishes the repo's zero-dependency Linux netlink `OwnedFd` pattern (it uses `libc`; `moq-cli` needs its own Linux-only `linux-raw-sys` dependency with `features = ["netlink"]`, since the workspace entry enables only `ioctl`).

### Approach

1. **Linux `NETLINK_ROUTE` watcher (`rs/moq-cli/src/rebind.rs`)**:
   - Under `#[cfg(target_os = "linux")]`, open a non-blocking `AF_NETLINK` / `NETLINK_ROUTE` socket subscribed to `RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR | RTMGRP_IPV4_ROUTE | RTMGRP_IPV6_ROUTE` wrapped in `tokio::io::unix::AsyncFd` (no timers or polling).
   - Drain all queued netlink messages per readable wakeup (debouncing multi-message transitions cleanly) and resync via address dump on `ENOBUFS`.
   - Parse `RTM_NEWADDR` / `RTM_DELADDR` (`ifaddrmsg` + `IFA_LOCAL`/`IFA_ADDRESS`), ignoring loopback, link-local, tentative, and deprecated addresses when choosing a replacement:
     - **Explicit IP bind (`--connect-bind <ip>:<port>` with non-unspecified IP)**: identify the interface holding `<ip>` at startup. When `<ip>` is removed or replaced on that interface and another same-family address is present on the interface, call `client.rebind(SocketAddr::new(new_ip, configured_port))` (preserving any configured nonzero port, since the old socket holds the port on the old IP and does not collide with `new_ip`, and passing `0` when the configured port is `0`) and update the tracked address; log and skip cleanly if no same-family address is up yet, rebinding once `RTM_NEWADDR` delivers one.
     - **Wildcard bind with a fixed nonzero port (`0.0.0.0:<nonzero>` or `[::]:<nonzero>`)**: skip automatic rebind (log clearly and leave the socket alone), because opening a second socket on the same wildcard address + port collides while changing to port `0` would break `connect::Config::bind`'s fixed-port contract.
     - **Wildcard bind with port `0` (default `[::]:0` or `0.0.0.0:0`)**: determine the local source address the kernel selects to reach the connected relay peer (e.g. via a non-sending UDP `connect()` + `getsockname()` lookup to the live connection's actual remote address, not a fresh DNS lookup or `Monitor::observed_address`, which is our own address as the peer sees it) and track it. On netlink address or route events, re-check the routed source address toward the relay and call `client.rebind(SocketAddr::new(bind.ip(), 0))` **only** when that routed source address actually changed or was removed (so unrelated Docker/VPN/secondary-NIC address churn or IPv6 privacy rotations on unused interfaces never spuriously migrate a healthy session).
   - Log successful rebinds at `info` (`old -> new`) and non-fatal refusals (such as WebSocket/TCP-only clients or transient bind failures) at `debug`/`warn` without tearing down the session.
   - After a failed rebind, keep the replacement pending and try again on the next netlink event or connection lifecycle change from `Monitor` (such as the old path going offline), so a briefly occupied port does not strand redials on the removed address. `Error::Closed` is terminal (a fixed-port endpoint whose socket already failed is never replaced), so log it once and stop retrying.
   - Provide a no-op stub on non-Linux platforms so `spawn_moq` stays clean and cross-platform.
2. **Wire into `spawn_moq` (`rs/moq-cli/src/main.rs`)**:
   - Spawn the watcher task whenever `spawn_moq` constructs a `--connect` `client` (skipping `#[cfg(test)]` `Net.sim` runs and fixed-port wildcard binds), scoped to the pipeline's task lifecycle so shutdown drops the netlink fd cleanly before `client.close()`. The main loop exits on the first finished task, so the watcher must never complete or fail its `JoinSet`: do not spawn the non-Linux stub, and on a netlink open or read error log it, disable the watcher, and stay pending.
3. **Verification**:
   - Unit tests for `RTM_NEWADDR`/`RTM_DELADDR` parsing and bind-selection logic (explicit IP rotation preserving both port `0` and a nonzero pinned port, wildcard port `0` triggering only when the routed source toward the relay changes, wildcard nonzero port skipped, unrelated interfaces / Docker / VPN / link-local / loopback churn ignored, `ENOBUFS` resync, failed rebind retried on the next netlink or lifecycle event).
   - Linux network-namespace integration test publishing/playing over QUIC through `moq` CLI while rotating the client interface's IP (`ip addr add` / `ip addr del`), verifying the session migrates without redial and media continues across the address change.
   - Run `just check`.

Public API: none beyond the accessor under Waiting (CLI behavior improvement, zero new flags). Wire: none.

## Waiting

- Maintainer: `connect::Config::bind` promises an explicit address binds as given. May the watcher move an explicit `--connect-bind <ip>` to another address on the same interface once that IP is removed?
  - Yes, and document it on `--connect-bind` (Recommended) - the session is already dead on a removed address, and address rotation keeps working for pinned binds
  - No, leave explicit binds alone - never sends from an address the user did not configure, but pinned clients do not migrate
- Maintainer: the wildcard path needs the live QUIC connection's remote address, which `moq-tokio` does not expose to dialers. How should `moq-cli` get it?
  - Add a read-only `Monitor::remote_address` beside `observed_address` (Recommended) - additive, and correct after a connection race or redirect
  - Rebind on any address or route change - no public API, but unrelated interface churn migrates healthy sessions

## Hosts

- linux - `NETLINK_ROUTE` address watcher and network-namespace integration test are Linux-only

## Related

- [Stateful Monitor watch cursors, atomic Connection::live snapshot, and Connection::redial in moq-tokio](/quest/0.23/tokio-connection-monitor-live.md) - sibling `moq-tokio` reconnect wakeup/handover API
