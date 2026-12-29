<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

[![Documentation](https://docs.rs/moq-tokio/badge.svg)](https://docs.rs/moq-tokio/)
[![Crates.io](https://img.shields.io/crates/v/moq-tokio.svg)](https://crates.io/crates/moq-tokio)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-tokio

Tokio-based connection helpers for native [Media over QUIC](https://moq.dev) applications, on top of [moq-net](https://github.com/moq-dev/moq/tree/main/rs/moq-net).

Establishes MoQ connections over a few different transports, all compiled in and picked at runtime by URL scheme or config:

- **WebTransport** (HTTP/3) via [kuic](https://crates.io/crates/kuic)
- **Raw QUIC** with ALPN negotiation
- **WebSocket** as a fallback when QUIC isn't available
- **TCP**, **TLS**, and **Unix sockets** (Unix only) via [qmux](https://crates.io/crates/qmux)

Also handles TLS, certificate generation, logging setup, and reconnection logic, with Usage-derived configuration ready for binaries. Default Cargo features are `env-filter`, `http-cert`, `mdns`, `toml`, and `watch` (plus optional `json` and `jemalloc`).

## Examples

- [Publishing a chat track](https://github.com/moq-dev/moq/blob/main/rs/moq-tokio/examples/chat.rs)

See the [API documentation](https://docs.rs/moq-tokio/) for details.

## Fixed destinations

`connect::Addr::pinned(url, addresses)` supplies fixed socket addresses while
keeping the original URL for TLS verification and the request authority. Pass the
result to `Client::connect`, or combine it with other destinations using `Addrs`.
The client races the supplied addresses on its existing endpoint; WebSocket
fallback uses the same fixed addresses without another DNS lookup.

The constructor returns `connect::Error` for an empty list, unsupported scheme, or
missing host. Fixed
destinations support `https`, `wss`, `moqt`, and `moql`. Reconnects retain the fixed
addresses, and accepted peer redirects terminate with `Error::PinnedRedirect`,
including in one-shot mode. With mixed `Addrs`, the target that establishes the
session determines its redirect policy; unused pinned fallbacks do not restrict it.
To refresh DNS on a live connection, resolve the peer and call `Connection::set_addrs` with a
rebuilt `Addrs`. Address filtering belongs to the caller.

Call `Client::rebind(address)` when the device changes networks: live QUIC sessions move to a
socket on the new address without a redial, and later dials leave from it. Watching the network
interfaces belongs to the caller.

To request a fresh session after a network or credential change, call `Connection::redial()`.
This wakes backoff, restarts a pending dial, or hands the serving session over to a replacement.
Clones share the change. Use `connection.monitor().lifecycle()` to follow the handover or
`connection.monitor().watch()` to include address reports. Read `connection.live()` once to
get the transport, version, peer identity and statistics from the same session.

`listen.tls` and `connect.tls` hold flags and TOML keys. For what they cannot say, set
`server::Config::tls` or `client::Config::tls` to a policy built in Rust, such as one whose
`provider` chooses a rustls crypto provider for that listener or dialer. Each QUIC endpoint shares its TLS provider, including after a reconnect.
A client sharing a listener's socket inherits its provider. An explicit provider must be the
same handle. Other unset fields use the process default, installing rind if needed. See `moq_tokio::crypto` for
what stays on rind. On rind, TLS setup checks support
before using crypto:
x86\_64 needs no optional CPU extensions, aarch64 needs NEON, and armv7 is supported.
Raspberry Pi 4, CM4, and Zero 2 W use rind's paths without aarch64 crypto extensions.
