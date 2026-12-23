# [S] Require verified TLS schemes for LAN peers and pin localhost

## Goal

LAN peer dials in `moq-relay` only allow verified TLS schemes (never plaintext or HTTP fingerprint bootstrap, even when a fingerprint or `insecure` is set), and `Candidates::resolve` in `moq-tokio` resolves `localhost` directly to `moq_net::loopback::ADDRS` without calling the system resolver.

Non-goals: statically configured or API cluster peers, `*.localhost` subdomains, and mDNS membership or proof rules.

## Plan

Context: [#13315](https://github.com/moq-dev/moq/pull/13315) bounded the HTTP certificate-fingerprint fetch and pinned `localhost` in the HTTP clients (`rs/moq-tokio/src/quic/backend.rs:49`, `rs/moq-auth/src/client.rs:74`, `rs/moq-relay/src/http_client.rs:28`), and [#3648](https://github.com/moq-dev/moq/pull/3648) added mDNS LAN peer meshing to `Cluster`. Neither applied those rules to session dials.

Settled decision (maintainer): do not allow `http://` at all on LAN peers, even when a certificate fingerprint is supplied (rejected: allowing `http://` when pinned or when `tls.insecure` is enabled).

- **LAN verified-scheme allowlist (`rs/moq-relay/src/cluster.rs`)**:
  - Replace `lan_unpinned` (`rs/moq-relay/src/cluster.rs:517-522`) and the `if peer.fingerprint.is_none()` guard in `DialTarget::from_lan_peer` (`rs/moq-relay/src/cluster.rs:490-513`) with an unconditional allowlist check over every URL in `peer.urls()`.
  - Allow only the verified TLS schemes supported by `moq-tokio` (`rs/moq-tokio/src/client.rs:118,140-145,648-695`): `https`, `moqt`, `moql`, `wss`, and `tls`.
  - Reject `http`, `ws`, `tcp`, `unix`, and any other scheme on LAN peers regardless of whether `peer.fingerprint` or `tls.insecure` is set. In particular, `rs/moq-tokio/src/websocket.rs:466-468` rewrites `http://` to plaintext `ws://` (`needs_tls = false`) even when a fingerprint is pinned, whereas `https` (rewritten to `wss` with `needs_tls = true` at lines 470-472), `wss` (line 475), `moqt`/`moql` (`rs/moq-tokio/src/quic/backend.rs:706,744`), and `tls` (`rs/moq-tokio/src/tcp.rs:192-215`) all verify the configured TLS roots or pinned fingerprint.
  - Because `DialTarget::from_lan_peer` no longer inspects `tls` (`moq_tokio::tls::allows_http_bootstrap`), simplify its signature (`rs/moq-relay/src/cluster.rs:490`, caller at `rs/moq-relay/src/cluster.rs:3198`) and drop the `_relay`-gated `pub use bootstrap::allows_http_bootstrap` in `rs/moq-tokio/src/tls.rs:55-56` if nothing outside `moq-tokio` still uses it.
  - Also validate the advertised `--cluster-node` scheme in `lan_discovery` (`rs/moq-relay/src/cluster.rs:3739-3775`, validated via `Config::lan_node` at `rs/moq-relay/src/cluster.rs:1135-1141`) against the same verified-scheme allowlist so `--cluster-lan` fails at startup rather than advertising an `http://` or other unverified URL that every LAN peer will reject.
  - Update `doc/bin/relay/cluster.md:99` (which currently says an `http://` LAN node URL without a fingerprint is skipped unless `connect.tls` sets `fingerprint` or `insecure`) to document the verified-scheme allowlist instead.
- **Pin `localhost` in `Candidates::resolve` (`rs/moq-tokio/src/resolve.rs`)**:
  - In `Candidates::resolve` (`rs/moq-tokio/src/resolve.rs:212-234`), after IP-literal parsing, check `domain.eq_ignore_ascii_case(moq_net::loopback::NAME)` (case-insensitive because non-special schemes such as `moqt://LocalHost/` do not lowercase `Host::Domain`) and return `Self::fixed(moq_net::loopback::ADDRS.map(|addr| SocketAddr::new(addr.ip(), port)))`.
  - Update the `resolves_localhost` test (`rs/moq-tokio/src/resolve.rs:895-905`) so it keeps exercising `getaddrinfo` offline (for example by calling `resolve` / `Query::start` directly or resolving another host) instead of hitting the new `localhost` short-circuit.
- **Tests**:
  - In `rs/moq-relay/src/cluster.rs` (replacing `lan_http_node_needs_a_fingerprint_or_configured_trust` at lines 5636-5652): table over scheme (`https`, `moqt`, `moql`, `wss`, `tls`, `http`, `ws`, `tcp`, `unix`) x fingerprint (`None`, `Some`) x `insecure` (`false`, `true`) confirming `http`, `ws`, `tcp`, and `unix` are rejected on LAN peers even with a fingerprint or `insecure`, while verified schemes succeed. Add a test that `lan_discovery` refuses advertising an unverified `--cluster-node` scheme.
  - In `rs/moq-tokio/src/resolve.rs`: test `localhost` and mixed-case `LocalHost` (for both `https://` and `moqt://`) resolve directly to `moq_net::loopback::ADDRS` at the URL's port without calling the system resolver, while preserving direct `getaddrinfo` test coverage.

Public API: none (dropping the internal `_relay`-feature re-export of `allows_http_bootstrap` if unused). Wire: none.

## Closes

- [#13327](https://github.com/moq-dev/moq/issues/13327)
