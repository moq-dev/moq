# [S] Treat auth-server 401 with WWW-Authenticate: Basic as unavailable

## Goal

Have `moq auth serve` include `WWW-Authenticate: Basic` on the `401` it sends for a missing or wrong `--listen-secret`, and have `moq-auth`'s HTTP client classify a `401` carrying a `WWW-Authenticate: Basic` challenge as `unavailable` instead of `refused` so live sessions survive a recheck during secret misconfiguration while a plain `401` still refuses the client; document this contract in `doc/bin/relay/auth.md` for third-party auth servers.

Non-goals: changing refusal or mismatch log levels or connection spans (handled by [moq-dev/moq#12993](https://github.com/moq-dev/moq/pull/12993)); changing `403` handling or `Http::end` (which already treats non-2xx as unavailable); changing `js/auth` (which has no HTTP auth client or `listen-secret` server).

## Plan

Decided 2026-12-21 (maintainer, [moq-dev/moq#12950 comment](https://github.com/moq-dev/moq/issues/12950#issuecomment-7939921258)):
- ✅ `moq auth serve` adds `WWW-Authenticate: Basic` to the `401` it sends for a missing or wrong listen secret, and the relay treats a `401` with that header as `unavailable` instead of `refused`, so live sessions survive a recheck; a plain `401` keeps meaning the client was refused (rejected: treating every `401` as `unavailable`, which breaks third-party auth servers returning plain `401` to reject a client; returning `500`/`503` from the listen-secret guard instead of HTTP Basic auth's `401` challenge).

Guidance:

1. **`moq auth serve` (`rs/moq-auth/src/serve.rs`)**:
   - In `guard` (`rs/moq-auth/src/serve.rs:828`), return `(StatusCode::UNAUTHORIZED, [(axum::http::header::WWW_AUTHENTICATE, "Basic")])` when the Basic secret is missing or mismatched, keeping the `warn!` log added by [moq-dev/moq#12993](https://github.com/moq-dev/moq/pull/12993).
2. **`moq-auth` HTTP client (`rs/moq-auth/src/client.rs`)**:
   - In `Http::request` (`rs/moq-auth/src/client.rs:400`), when `status == reqwest::StatusCode::UNAUTHORIZED`, inspect the response's `WWW-Authenticate` header(s) before falling through to `Failure::Refused`.
   - If any `WWW-Authenticate` header carries a `Basic` challenge (RFC 7235: case-insensitive `basic` auth scheme, bare or followed by whitespace/parameters such as `Basic realm="auth"`, including among comma-separated challenges), return `Err(Failure::Unavailable(...))` with a message indicating the auth server rejected the relay's credentials.
   - Leave a `401` without a `Basic` challenge (including a plain `401`, a JSON refusal body with no `Basic` challenge, or a non-Basic scheme like `Bearer`) returning `Failure::Refused`.
   - Because `Failure::Unavailable` already retries with backoff while the existing grant holds until `expires` on `revalidate` and maps to `reason="unavailable"` / HTTP 502 / application code 502 on `connect`, no separate relay refusal mapping is needed.
3. **Docs (`doc/bin/relay/auth.md`)**:
   - Update the Connect (`doc/bin/relay/auth.md:74,91`), Revalidate (`doc/bin/relay/auth.md:111`), and The link (`doc/bin/relay/auth.md:138`) sections to state that a `401` carrying `WWW-Authenticate: Basic` is treated as `unavailable` (counted as `unavailable` on connect; retried while live sessions survive until `expires` on revalidate), while a plain `401` without `WWW-Authenticate: Basic` refuses the client as `refused`.
   - Explain this explicitly for third-party auth servers and proxies: send `WWW-Authenticate: Basic` only when rejecting the relay's own Basic secret, and omit it when rejecting an end-user credential.
   - Note: [moq-dev/moq#12752](https://github.com/moq-dev/moq/pull/12752) rewrites `doc/bin/relay/auth.md`; apply the update against whichever version is on `main` when starting.
4. **Tests (`rs/moq-auth/src/serve/test.rs`, `rs/moq-auth/src/client.rs`, `rs/moq-relay/tests/integration/auth_lifetime.rs`)**:
   - `serve/test.rs`: verify missing and wrong listen secrets answer `401` with `WWW-Authenticate: Basic`.
   - `client.rs` (extending `refusals_and_outages_refuse_at_connect` at `rs/moq-auth/src/client.rs:1212`): verify `401` with `WWW-Authenticate: Basic`, `Basic realm="auth"`, and lowercase `basic` return `Error::Unavailable`, while plain `401` and `401` with `WWW-Authenticate: Bearer` return `Error::Refused`. Verify a live lease survives `revalidate` when the server starts returning `401` + `WWW-Authenticate: Basic`.
   - Relay integration test: verify connect against a wrong-secret `moq auth serve` increments `moq_relay_sessions_refused_total{reason="unavailable"}` (not `"refused"`), and a live session survives a recheck during a secret mismatch.

Public API: none (refines `401` + `WWW-Authenticate: Basic` classification onto existing `moq_auth::Error::Unavailable`). Wire: none (HTTP `WWW-Authenticate: Basic` between relay and auth server).

## Waiting

- moq-dev/moq: [moq-dev/moq#12993](https://github.com/moq-dev/moq/pull/12993) must merge first; it fixes the logging half of [#12950](https://github.com/moq-dev/moq/issues/12950) (`rs/moq-auth/src/serve.rs` and `rs/moq-relay/src/connection.rs`); check with `gh pr view 12993 -R moq-dev/moq --json state`

## Closes

- [#12950](https://github.com/moq-dev/moq/issues/12950)
