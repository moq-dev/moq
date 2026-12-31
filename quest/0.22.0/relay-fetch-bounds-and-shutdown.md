# [S] Bound relay /fetch and cluster HTTP client, fix HTTP/1.1 shutdown hang, and fix CORS/refresh edge cases

## Goal

Fix the verified DoS-bound, graceful-shutdown, HTTP routing, and auth-refresh bugs in `rs/moq-relay` ahead of `0.23.0`:

1. **Unbounded `/fetch` concurrency (`rs/moq-relay/src/web.rs:1349-1568`):** Gate `/fetch` behind a `source::Limit` (matching `/announced`'s global/per-source/IPv6-`/48` caps) so a malicious client cannot pin unbounded concurrent `ServeGroup` tasks, upstream subscriptions, and auth leases, while preserving steady slow-reader completion (`a_slow_http_fetch_outlives_the_deadline` at `web.rs:2125-2143`).
2. **Unbounded `--cluster-api-url` HTTP body & ambient proxy (`rs/moq-relay/src/http_client.rs:28-31, 124-136`):** Stream response chunks up to a hard byte cap (e.g. `1 MiB`, matching `rs/moq-auth/src/client.rs:25`), store `Bytes` without cloning, and disable ambient `HTTP(S)_PROXY` env vars unconditionally (matching `moq-auth`).
3. **Graceful shutdown `closable()` hangs on idle HTTP/1.1 keep-alive & idle HTTP/2 connections (`rs/moq-relay/src/listener/idle.rs:577-584`, `rs/moq-relay/src/listener.rs:422-439`):** Ensure idle connections resolve `closable()` and invoke `graceful_shutdown()` promptly on shutdown instead of waiting forever on `state.http2.notified()`.
4. **`get_cors` overriding embedder `OPTIONS` policies (`rs/moq-relay/src/web.rs:682-704`):** Keep `get_cors` on the full router (preserving documented default GET CORS for embedder routes without their own policy per `web.rs:519-520` and `tests/integration/embed.rs:129-195`), but invoke `next.run(request)` first on `OPTIONS` and apply the default `GET` preflight response only when the embedder's router did not handle `OPTIONS` (e.g. `405 Method Not Allowed` with no embedder CORS headers).
5. **`/fetch//<track>` empty broadcast path & `/fetch/foo/` empty track (`rs/moq-relay/src/web.rs:1360-1370`):** Reject empty broadcast path segments and empty track names with `400 Bad Request` before calling `admit_http`.
6. **Auth refresh & outage edge cases:**
   - `Refresh::reissue` (`rs/moq-relay/src/auth/refresh.rs:492-516`): explicitly reject with `Verdict::of(ended, &self.owner).code()` when `self.connection` is still `Some` but `ended` is `Some` (rather than silently dropping `request` as `Unauthorized("unanswered")`).
   - Update `self.admitted.tier` and `self.admitted.label` on revalidation (`refresh.rs:285-296, 535`, matching `Lease::gateway_ended`).
   - `packaged::Server::hint` (`rs/moq-relay/src/auth/packaged.rs:50-68`): complete `self.told` (or apply a cooldown) once the TCP probe sees the local port is listening, avoiding per-request TCP connect churn during local auth outages.

Non-goals: splitting `rs/moq-relay/src/web.rs` into submodules or unifying `Lease`/`Refresh` into a shared state machine (tracked in [relay-web-split-and-auth-state.md](/quest/0.23.x/relay-web-split-and-auth-state.md)); changing public relay CLI flags or HTTP endpoints.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified relay DoS-bound, shutdown, CORS, and auth-refresh bugs in `0.22.0` ahead of `0.23.0`.

### Steps

1. **Bound `/fetch` and fix path parsing + `get_cors` (`rs/moq-relay/src/web.rs`):**
   - Add a `source::Limit` guard to `serve_fetch` (with documented global/per-source/IPv6-`/48` caps matching `/announced`), without breaking `a_slow_http_fetch_outlives_the_deadline` (`web.rs:2125-2143`).
   - Reject `/fetch` paths where the broadcast path or track name is empty (`path.iter().all(|s| s.is_empty()) || track.is_empty()`).
   - Keep `get_cors` on the full router, run `next.run(request)` first for `OPTIONS`, and emit the default `GET` preflight response only when the inner router did not handle `OPTIONS` (preserving both `tests/integration/embed.rs:129-195` default embedder CORS and embedders that define their own `OPTIONS`/CORS policy).
2. **Cap cluster HTTP client (`rs/moq-relay/src/http_client.rs`):**
   - Stream `response.chunk().await` up to `MAX_BODY` (1 MiB), returning an error on oversize responses; keep `Bytes` in `CacheEntry` (zero double-allocation clone); call `.no_proxy()` unconditionally on the `reqwest::ClientBuilder`.
3. **Fix idle HTTP/1.1 & HTTP/2 graceful shutdown (`rs/moq-relay/src/listener/idle.rs`, `listener.rs`):**
   - Track whether an HTTP/1.1 upgrade-capable request is actively being read vs truly idle (or resolve `closable()` for idle HTTP/1.1 keep-alive / established HTTP/2 connections while still protecting in-flight HTTP/1 upgrade requests), so `shutdown.started()` promptly triggers `connection.as_mut().graceful_shutdown()`.
4. **Fix `Refresh::reissue`, stale `admitted` metadata, and `packaged::Server::hint` (`rs/moq-relay/src/auth/{refresh,packaged}.rs`):**
   - Add the missing `else` rejection branch in `Refresh::reissue`, update `admitted.tier`/`label` on revalidation, and stop re-probing `localhost:4440` on every admission failure once a listening socket is observed.
5. **Tests & verification:**
   - Add targeted unit/integration tests covering `/fetch` concurrency limit (keeping `a_slow_http_fetch_outlives_the_deadline` green), `/fetch//video` -> `400`, embedder custom `OPTIONS` preservation alongside `tests/integration/embed.rs` default GET CORS, oversized `--cluster-api-url` body rejection, graceful shutdown of an idle HTTP/1.1 keep-alive connection, `Refresh::reissue` after `owner.closed()`, and `admitted.tier`/`label` updates.
   - Run `just rs fast moq-relay` and `just check`.

Public API: none. Wire: none.

## Related

- [Split moq-relay web.rs monolith and unify Lease/Refresh auth state machine](/quest/0.23.x/relay-web-split-and-auth-state.md) - structural follow-up in `0.23.x`
