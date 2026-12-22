# [S] Add /ready endpoint for relay drain state

## Goal

Add an unauthenticated `GET /ready` endpoint on both the public web router and the internal ops router that returns `200 ok` while the relay is serving and `503` from the moment a shutdown drain starts, while `/health` remains a pure `200 ok` liveness probe, and update the relay docs to point load balancers at `/ready`.

Non-goals: adding host overload, CPU/memory, or external dependency checks to `/ready` or `/health` ([moq-dev/moq#1746](https://github.com/moq-dev/moq/pull/1746) deliberately removed load-shedding checks); changing `/health` to return `503` during drain; gating `/ready` on cluster peer or auth server reachability.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12951](https://github.com/moq-dev/moq/issues/12951)):
- ✅ Add `GET /ready` returning `503` once a shutdown drain starts while keeping `GET /health` as a pure `200 ok` liveness probe, and update hosting/production/HTTP docs to point load balancers at `/ready` (rejected: returning `503` from `/health` during drain, which breaks liveness probes that restart a draining process; re-introducing host-load or dependency checks, which [moq-dev/moq#1746](https://github.com/moq-dev/moq/pull/1746) deliberately removed).

Guidance:

1. **Drain state helper (`rs/moq-relay/src/shutdown.rs`)**:
   - `Observer::deadline()` (`rs/moq-relay/src/shutdown.rs:286`) already returns `Option<Instant>`, `None` before `Trigger::start` (and for `Observer::disabled()`) and `Some(_)` from the moment a drain starts.
   - Add an internal helper (e.g. `Observer::is_draining(&self) -> bool`) checking `self.deadline().is_some() || self.clients().deadline().is_some()`. When `Config::cluster_shutdown` splits external and peer drains (`Observer::with_external`, `rs/moq-relay/src/shutdown.rs:334-340`), `Internal` holds `peer_shutdown` (`rs/moq-relay/src/relay.rs:391`), so checking `clients()` ensures internal `/ready` also flips to `503` as soon as the external drain starts.
2. **Public web router (`rs/moq-relay/src/web.rs`)**:
   - Register `.route("/ready", get(serve_ready))` next to `.route("/health", get(serve_health))` in `Web::routes()` (`rs/moq-relay/src/web.rs:486`), before the WebSocket catch-all `/{*path}` (`rs/moq-relay/src/web.rs:497-501`). Like `/health`, this reserves `/ready` from WebSocket clients and stays unauthenticated so load balancers need no JWT.
   - `serve_ready` reads `WebState.shutdown` (`rs/moq-relay/src/web.rs:198`): returns `(StatusCode::OK, "ok\n")` while not draining and `(StatusCode::SERVICE_UNAVAILABLE, "draining\n")` once draining.
   - Keep `serve_health` (`rs/moq-relay/src/web.rs:953`) returning `(StatusCode::OK, "ok\n")` unconditionally.
3. **Internal ops router (`rs/moq-relay/src/internal.rs`)**:
   - Mirror `/ready` next to `/health` in `Internal::routes()` (`rs/moq-relay/src/internal.rs:283`) alongside `serve_health` (`rs/moq-relay/src/internal.rs:446`).
   - Return `503` when `state.shutdown` is `Some(shutdown)` and draining; otherwise return `200 ok`. Update the route lists in `Internal` / `Config` rustdoc.
4. **Docs (`doc/bin/relay/http.md`, `doc/setup/prod.md`, and `doc/setup/hosting.md` if present)**:
   - Update `doc/bin/relay/http.md` (where `GET /health` currently says "for load balancers") to keep `/health` as the liveness probe, add `/ready` as the load-balancer readiness probe returning `503` once draining (on both public and `[internal]`), and note that `/ready` reserves that path from WebSocket clients like `/health`.
   - Update `doc/setup/prod.md` (and `doc/setup/hosting.md` if [moq-dev/moq#12752](https://github.com/moq-dev/moq/pull/12752), which adds `hosting.md` and edits `prod.md` and `http.md`, has landed) to point load balancers at `/ready` and keep `/health` for liveness.
5. **Tests**:
   - Router tests on `Web` and `Internal`: `/ready` and `/health` return `200` before `Trigger::start()`, `/ready` returns `503` immediately after `Trigger::start()` while `/health` still returns `200`, and on a split `cluster_shutdown` internal `/ready` returns `503` once external drain starts.
   - End-to-end relay drain test: with an active session and a non-zero drain timeout, trigger shutdown and verify `/ready` returns `503` on both public and internal listeners while `/health` still returns `200` and `moq_relay_draining_sessions` is `1`.

Public API: none (additive `GET /ready` HTTP route on public web and internal routers; reserves `/ready` from the public WebSocket catch-all alongside `/health`). Wire: none.

## Closes

- [#12951](https://github.com/moq-dev/moq/issues/12951)

## Related

- [Warn on expired TLS certificates and expose cert metrics](/quest/0.22.x/relay-cert-expiry-metrics.md) - also edits `rs/moq-relay/src/internal.rs` and `doc/bin/relay/http.md`
- [Expose per-session stats in /sessions and build_info in /metrics](/quest/0.22.x/relay-session-stats-build-info.md) - also edits `rs/moq-relay/src/internal.rs` and `doc/bin/relay/http.md`
