# [S] Refuse combining URL ?jwt= with configured tokens

## Goal

Refuse combining a caller-configured URL `?jwt=` query parameter with non-empty configured `tokens` across `moq-tokio`, `moq-ffi` (+ all retained bindings: Python, Go, Swift, Kotlin, C++, C), and `@moq/net`, matching how `@moq/net` already refuses `setupToken` + URL `?jwt=`, while continuing to allow peer-supplied GOAWAY redirect URIs to carry their own `?jwt=` alongside configured `tokens`, so callers never silently mix a static URL connection credential with a separate `tokens` list without breaking authenticated GOAWAY handovers.

Non-goals: removing `?jwt=` support when `tokens` is empty (URL-only credentials remain valid), rejecting peer GOAWAY redirect URIs that carry `?jwt=` for the target endpoint (`rs/moq-net/src/reconnect/redirect.rs:9-10`), or changing in-band `Auth::add` behavior on an already-established session.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Refuse combining a URL `?jwt=` query parameter with non-empty `tokens` in `0.23` across Rust (`moq-tokio`), `moq-ffi` (+ all retained bindings), and JS (`@moq/net`), keeping `0.22.x` non-breaking while `phase = "additive"` (rejected: warning only; leaving silent precedence indefinitely).

Verified state on `main` (`7ae570519b`):
- `js/net/src/connection/connect.ts:411-416` and `js/net/src/connection/reload.ts:746-750`: `@moq/net` already throws `TypeError("setupToken cannot be combined with a URL jwt")` when `setupToken` is paired with `?jwt=` on the primary or WebSocket fallback URL, while `js/net/src/connection/tokens.ts:39-40` keeps a URL `?jwt=` as the connection credential and sends configured `tokens` over AUTH instead. Crucially, `Reload` passes peer GOAWAY redirect URLs (which may carry a fresh `?jwt=` for the redirect target) together with `signed.tokens` into `establish()` at `reload.ts:746-750`, so any check inside `establish()` must distinguish caller-configured URLs from GOAWAY redirects.
- `rs/moq-net/src/reconnect/redirect.rs:9-10`, `rs/moq-tokio/src/connect.rs:652-655`, `rs/moq-net/src/auth/tokens.rs:14-18`, and `rs/moq-ffi/src/session.rs:28-31`: GOAWAY redirect URIs are dialed as given and "must carry whatever credentials the new endpoint needs", while caller-configured URLs with `?jwt=` plus non-empty `tokens` currently silently demote `tokens[0]` from the connection credential to an in-band AUTH token (which fails on versions without AUTH and creates surprising split-credential behavior).

Implementation guidance:
- **Rust (`rs/moq-net/src/auth/tokens.rs`, `rs/moq-tokio/src/client.rs`, `rs/moq-tokio/src/connect.rs`, `rs/moq-tokio/src/connection.rs`)**:
  - Validate ONLY **caller-configured** target URLs (primary `Addrs` passed to `Client::connect` / `connect::Config` and any configured fallback URL, plus any URLs passed later to `Connection::set_addrs`): fail fast with a clear non-retryable configuration error (`Retry::Never`) if any caller-configured URL carries a `?jwt=` query parameter while `tokens` is non-empty (or while a `Dials` signer supplies per-dial tokens).
  - Do NOT refuse peer-supplied GOAWAY redirect URIs carrying `?jwt=` alongside configured `tokens`: keep the existing redirect credential path in `moq-net` (`tokens.rs`) so a GOAWAY redirect's `?jwt=` serves as that dial's connection credential while configured `tokens` continue riding in-band AUTH (and document this explicitly).
  - Decide explicitly how a lone empty `?jwt=` on a caller-configured URL is treated (refuse any `jwt` query param beside `tokens`, matching `js/net/src/connection/connect.ts:413`'s `url.searchParams.has("jwt")`, so Rust and JS share one unambiguous rule).
- **`moq-ffi` and all retained bindings (`rs/moq-ffi/src/session.rs`, `py/`, `go/`, `swift/`, `kt/`, `cpp/`, `c/`)**:
  - Surface the caller-config refusal as `MoqError::Config` (or `MoqError::Refused` per [moq-ffi MoqError variants for refused connects and invalid local writes](/quest/0.23/ffi-refused-error.md), with `MoqRetry::Never`), update docstrings on `MoqClientConfig::tokens` and every binding wrapper, and run `just test interop --all`.
- **JS (`js/net/src/connection/connect.ts`, `js/net/src/connection/reload.ts`, `js/net/src/connection/tokens.ts`)**:
  - Check caller-configured URLs at the public `connect()` and `Connection` (`Reload`) entry points (NOT unconditionally on redirect dials inside `establish()`): throw `TypeError` when caller-configured `url` or `websocket?.url` has `?jwt=` beside non-empty `tokens` or `dials`, matching `setupToken`.
  - Keep `Reload`'s GOAWAY redirect path (`reload.ts:746-750`) passing a redirect URI's `?jwt=` alongside configured `tokens` into `establish()` without throwing (using an internal flag or validating caller-configured URLs before the redirect loop), and keep the redirect `?jwt=` + AUTH branch in `tokens.ts` intact and tested.
  - Add dedicated unit tests in both Rust (`moq-net`/`moq-tokio`) and JS (`js/net`) verifying that (a) caller-configured `?jwt=` + `tokens` is refused immediately, and (b) a peer GOAWAY redirect to `https://relay:5443/room?jwt=<fresh>` on a connection configured with `tokens: [t]` still succeeds cleanly.
- **Migration & docs**:
  - Document the breaking check in `rs/moq-tokio/MIGRATE.md`, `rs/moq-net/MIGRATE.md`, `rs/moq-ffi/MIGRATE.md`, and `js/net/MIGRATE.md` (telling callers to pass credentials solely via `tokens` or strip `?jwt=` before connecting; coordinate with `/quest/0.23.x/url-redaction-and-auth-renew.md` if shared redaction helpers ship in `0.23.x`), and mark the PR with `!`.
  - Update `doc/lib/rs/moq-tokio.md`, `doc/lib/js/net.md`, and binding docs.

Public API: breaking in `moq-tokio`, `moq-net`, `moq-ffi` (+ all retained bindings), and `@moq/net` (callers that previously combined URL `?jwt=` with non-empty `tokens` now receive a configuration error; lands in `phase = "breaking"`). Wire: none.

## Related

- [moq-ffi MoqError variants for refused connects and invalid local writes](/quest/0.23/ffi-refused-error.md) - `0.23` FFI non-retryable error mapping
- [Redesign URL redaction and cross-language JWT renewal in 0.23](/quest/0.23.x/url-redaction-and-auth-renew.md) - `0.23` successor for reverted `#14496`
- [Gapless credential switch on live connections](/quest/0.24/connection-credential-switch.md) - `0.24` credential handover work
