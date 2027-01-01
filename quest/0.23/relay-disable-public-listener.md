# [S] Add explicit listen.enabled = false opt-out for headless and cluster-only relays

## Goal

Add an explicit `listen.enabled = false` (`--listen-enabled=false` / `MOQ_LISTEN_ENABLED=false`) public-listener opt-out to `moq-tokio` and `moq-relay` so headless and cluster-only nodes bind no public UDP/TCP/Unix socket, require no public TLS identity, settle `runtime.workers = auto` to `Shared`, reject contradictory listener/worker/LAN settings, and run `cluster.listen` or outbound `cluster.connect` without `serve_shared` failing on `Error::NoBackend`, while preserving standalone `[::]:443` defaults.

Non-goals: inferring public-listener opt-out from `cluster.listen` or `cluster.connect` (would silently alter existing standalone relays); introducing `Bind::None` (keep `Bind` strictly a valid address); or changing `cluster.listen`, `web.http`, or `web.https` defaults.

## Plan

Imported 2027-01-01 from [moq-dev/moq#15170](https://github.com/moq-dev/moq/issues/15170).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15170`): ✅ plan `[S]` in `quest/0.23/` (unblocking `kixel-ai/kixel#36` ahead of `0.23.0`, matching `quest/0.23/README.md:54-56`) using explicit `listen.enabled = false` (`--listen-enabled=false` / `MOQ_LISTEN_ENABLED=false`) on `moq_tokio::listen::Config` (rejected: inferring opt-out from `cluster.*`; adding `Bind::None`; binding a throwaway loopback listener in `kixel`).

### Verified locations and catches on `origin/main`

- `rs/moq-tokio/src/listen.rs:11-20, 94-184, 245-285, 306-331`: `Bind` is strictly `Addr(SocketAddr) | Host(String, u16)`; `listen::Config` lacks an `enabled` toggle; `Config::resolve()` destructures every field exhaustively and must handle `enabled`.
- `rs/moq-tokio/src/server.rs:147-166, 462-485, 839`: `listen::Config::serves_quic()` returns `true` whenever `bind.is_none()` and no TCP/Unix stream listener is configured, forcing `DEFAULT_BIND` (`[::]:443`) and `listen.tls`; `Server::accept()` returns `Err(Error::NoBackend("no listener to accept from"))` when neither QUIC nor stream listeners exist.
- **Crash trap 1 (`rs/moq-relay/src/relay.rs:1037` + `rs/moq-tokio/src/server.rs:839`)**: `let listening = !quic_on_workers || !server.accept_health().is_empty();` evaluates to `true` when public QUIC is disabled (`quic_on_workers == false`) and there are no stream listeners, calling `serve_listening` -> `server.accept()` -> immediate `Err(Error::NoBackend("no listener to accept from"))`.
- **Validation gap 2 (`rs/moq-relay/src/config.rs:575-621`)**: `settle_workers()` only downgrades `Workers::Auto` to `Shared`; `check_runtime()` does NOT reject explicit `runtime.workers = Count(n)` (or supplied QUIC worker sockets) when `listen.enabled = false`, which slips into `serves_tls()` (`config.rs:577`) and attempts to launch QUIC workers on `DEFAULT_BIND` (`relay.rs:280`). Gate the new rejection on `!self.listen.config.is_enabled()` rather than `!serves_quic()`, because stream-only configs (`tcp.bind`/`unix.bind` with no `listen.bind`) explicitly allow `runtime.workers = Count(n)` or supplied QUIC worker sockets (`rs/moq-relay/src/config/tests.rs`: `auto_workers_settle_on_what_the_relay_serves`, `lan_discovery_needs_something_to_advertise`; `tests/integration/supplied_sockets.rs`).
- **Cluster listener clone and reset-secret catch (`rs/moq-relay/src/cluster/listen.rs:31, 127-145`)**: `cluster::listen::Config::server(&self, public, ...)` clones `config.listen.config` (inheriting `version`, `timeout`, and `reset.secret`) into the cluster listener's `moq_tokio::listen::Config`; it must reset `listen.enabled = None` so disabling the public listener does not disable or invalidate `--cluster-listen`, and `moq-relay` must preserve `listen.reset.secret` for `cluster.listen` when `listen.enabled = false` + `cluster.listen.bind.is_some()` (while still rejecting unused `listen.reset.secret` when neither public QUIC nor `cluster.listen` is bound).
- **Cross-section audit targets**: `serves_tls()` (`config.rs:575-580`), `dials_from_listener()` (`:628-631`), `check_dial_bind()` (`:634-640`), `check_handoff()` (`:643-674`), `check_lan()` (`:677-694`), `with_listen_cids` (`:433`), `listen_hook` (`:492-496`), `resolve_https()` (`:552-571`), `web::Builder::with_listen` (`web.rs:254-258`), and `Relay::assemble` (`relay.rs:230-455, 503`).

### Implementation steps

1. **Add `listen.enabled` and fail-closed validation in `rs/moq-tokio`**:
   - Add `pub enabled: Option<bool>` to `moq_tokio::listen::Config` (`rs/moq-tokio/src/listen.rs:94-184`) with `#[usage(name = "listen-enabled", long = "listen-enabled", env = "MOQ_LISTEN_ENABLED", setting = "listen.enabled")]` and `#[serde(default, skip_serializing_if = "Option::is_none")]`, plus helper `pub fn is_enabled(&self) -> bool { self.enabled.unwrap_or(true) }`. Keep `Bind` (`listen.rs:11-20`) unchanged.
   - Update `listen::Config::validate()` (`listen.rs:245-259`): when `!self.is_enabled()`, fail loudly if combined with any `listen.bind`, `listen.tcp.bind`, `listen.tcp.tls`, `listen.unix.bind`, `listen.unix.allow`, `listen.tls.{cert,key,generate,root}`, `listen.reset.secret`, or `listen.cids` (while leaving `listen.version` and `listen.timeout` readable by `cluster.listen` and `web` per `cluster/listen.rs:127-132` and `web.rs:254-258`).
   - Update `listen::Config::resolve()` (`listen.rs:306-331`) to refuse `!self.is_enabled()` with `Error::NoBackend` so external QUIC runtimes never silently fall back to `DEFAULT_BIND`.
   - Update `listen::Config::serves_quic()` (`rs/moq-tokio/src/server.rs:147-149`) to return `false` when `!self.is_enabled()`.
   - Update `server::Config::init` (`rs/moq-tokio/src/server.rs:451-505`): when `!config.listen.is_enabled()`, validate `config.routing.validate_stream_only()?` (refusing `listen.routing.*`: `preferred_v4`, `preferred_v6`, `lb.id`), refuse `config.tls.is_some()` and any supplied public `udp`/`tcp`/`unix` sockets, skip QUIC/stream/TLS initialization, and return a valid `Server` with `local_addr() == None` and empty `accept_health()`.
2. **Wire headless mode and close validation/runtime traps in `rs/moq-relay`**:
   - **Fix Validation gap 2 (`rs/moq-relay/src/config.rs:586-621`)**: in `check_runtime()`, reject explicit `runtime.workers = Count(_)` and supplied QUIC worker sockets whenever `!self.listen.config.is_enabled()` (not `!serves_quic()`, preserving existing stream-only + explicit workers / supplied-sockets configs), ensuring `runtime.workers` cannot slip into `serves_tls()` or bind `DEFAULT_BIND` when the public listener is disabled. Verify `settle_workers()` settles `Workers::Auto` to `Workers::Shared` and `runtime.io_uring = true` is rejected.
   - **Reset `enabled` and preserve `reset.secret` for `cluster.listen` (`rs/moq-relay/src/cluster/listen.rs:138-145` & `rs/moq-relay/src/relay.rs:219, 342-357`)**: in `cluster::listen::Config::server()`, clear `listen.enabled = None` after cloning `public` so `--cluster-listen` binds normally with `public`'s `version`, `timeout`, and `reset.secret` when `listen.enabled = false`. In `Relay::assemble`, when `!config.listen.config.is_enabled() && config.cluster.listen.bind.is_some()`, clear `listen.reset.secret = None` on the disabled public `server_config.listen` copy so `server_config.init()` does not reject a reset secret actively consumed by `cluster.listen` (while leaving `listen.reset.secret` rejected when `listen.enabled = false` and `cluster.listen.bind` is unset).
   - **Audit all cross-section checks (`rs/moq-relay/src/config.rs` & `relay.rs`)**:
     - `serves_tls()` (`config.rs:575-580`) returns `false` -> `listen_hook` (`:492-496`) rejects `with_listen_{provider,reload,identity,resolver,client_auth}` hooks, and `Relay::assemble` (`relay.rs:230-239`) loads no public TLS identity (`addr = None`, empty public `certificates` at `relay.rs:374-455, 503`).
     - `with_listen_cids` (`config.rs:433`) fails loudly when `listen.enabled = false`.
     - `resolve_https()` (`config.rs:552-571`): `web.https` with its own `--web-https-cert`/`--web-https-key` (or `with_https_resolver`) continues to work when `listen.enabled = false`, while `web.https` attempting to inherit `listen.tls` fails loudly.
     - `dials_from_listener()` (`:628-631`) and `check_dial_bind()` (`:634-640`): cluster dials still leave from `cluster.listen` when configured, and outbound-only `cluster.connect` with `listen.enabled = false` may configure `connect.bind`.
     - `check_handoff()` (`:643-674`) and `check_lan()` (`:677-694`): `--cluster-lan` is rejected when `listen.enabled = false` (no public QUIC listener to advertise), and handoff checks remain sound with no public QUIC socket.
   - **Fix Crash trap 1 (`rs/moq-relay/src/relay.rs:1037`)**: replace `let listening = !quic_on_workers || !server.accept_health().is_empty();` with `let listening = server.local_addr().is_some() || !server.accept_health().is_empty();` so `serve_shared` does not call `serve_listening` -> `server.accept()` (`Error::NoBackend`) when no public listener is bound, and instead waits cleanly for shutdown/handoff while `serve_peers` / outbound `cluster.connect` / `web` / `internal` run.
3. **Verify full configuration matrix and negative regressions**:
   - Add automated tests in `rs/moq-tokio` and `rs/moq-relay` covering:
     - **Standalone default**: unset `listen.enabled` still binds `[::]:443` and preserves existing defaults.
     - **Headless `cluster.listen`-only**: `listen.enabled = false` + `cluster.listen` (both with and without `listen.reset.secret`) starts cleanly, opens zero public UDP/TCP/Unix sockets (`relay.local_addr().is_none()`), requires no public TLS identity, derives the cluster listener's stateless reset key when `listen.reset.secret` is set, and serves cluster peers without `serve_shared` exiting on `Error::NoBackend`.
     - **Headless outbound `cluster.connect`-only**: `listen.enabled = false` + outbound `cluster.connect` starts cleanly, opens zero public sockets, requires no public TLS identity, and connects/relays broadcasts outbound.
     - **Stream-only & combined**: existing `--listen-tcp-bind` / `--listen-unix-bind` stream-only (including explicit `runtime.workers = Count(_)` and supplied QUIC worker sockets) and combined QUIC + cluster configs remain unchanged.
     - **HTTPS with own cert + `listen.enabled = false`**: succeeds using `--web-https-cert`/`--web-https-key`.
     - **Contradictory flag rejections**: fail-closed tests for `listen.enabled = false` combined with `listen.bind`, `listen.tcp.bind`, `listen.unix.bind`, `listen.tls.*`, `listen.reset.secret` (when `cluster.listen` is unset), `listen.cids`, `listen.routing.*`, `runtime.workers = 2`, supplied QUIC worker sockets, `runtime.io_uring = true`, `cluster.lan`, `with_listen_cids`, `with_listen_*` TLS hooks, and `web.https` inheriting `listen.tls` (plus a startup/readback assertion that headless mode opens no public admission socket).
   - Run `just check` and `just ci`.

Public API: additive (`listen.enabled` / `--listen-enabled` / `MOQ_LISTEN_ENABLED` on `moq-tokio` and `moq-relay`). Wire: none.

## Closes

- [#15170](https://github.com/moq-dev/moq/issues/15170)
