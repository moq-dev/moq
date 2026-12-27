# [S] Add an optional WHIP bearer token to moq_webrtc::Client::publish

## Goal

Let a Rust `moq_webrtc::Client` publish to an RFC 9725 WHIP endpoint with an optional bearer token supplied separately from the URL. The token is sent on every HTTP request in that WHIP session, stays out of debug output, tracing, and errors, and cannot cross an HTTP redirect to another origin. Existing no-token publishing and WHEP pulling keep their behavior.

Non-goals: adding bearer authentication to `Client::pull` or `Client::pull_ingest` (WHEP is outside #14566), adding a WHIP trickle-ICE implementation, changing the WHIP server, adding a new `moq-webrtc` FFI surface, or changing the CLI when it has no remote WHIP token option today.

## Plan

Decided 2026-12-27 (maintainer, /quest-import of #14566): ✅ Plan a small additive [S] quest in 0.22.x for an optional RFC 9725 bearer token on moq_webrtc::Client::publish.

Verified on `origin/main`:

- `rs/moq-webrtc/src/client/mod.rs` exposes `Client::publish(url, source)` and a `client::Config` containing only the shared `DialPolicy`. `exchange` is the common SDP `POST` helper used by both `whip::dial` and `whep::dial`; `delete` is used by WHIP teardown.
- `rs/moq-webrtc/src/client/whip.rs` currently makes the initial SDP `POST` through `exchange`, then an optional same-origin `DELETE` for the `Location` resource. It does not make a client-side `PATCH` request for trickle ICE. The request path must still be centralized so any future WHIP `PATCH` uses the same authorization and redirect rules.
- The existing reqwest builder disables `Referer`, and `Error::http` removes URLs from reqwest errors. A bearer-bearing request must refuse a redirect to a different origin instead of relying on reqwest's one-hop sensitive-header stripping, since the locked reqwest/tower-http stack can restore original headers on a later redirect hop. Keep the existing same-origin resource filter and do not print the token in any new error or log.
- `rs/moq-cli/src/webrtc.rs` has no remote WHIP bearer-token flag. Its `--connect` URL is passed directly to `Client::publish`, so this quest does not add a CLI option.
- `rs/moq-ffi` has no `moq-webrtc` client or gateway surface. Do not invent FFI types or binding changes for this Rust-only client API.

### 1. Add a per-publish additive API

- Add a public, `#[non_exhaustive]` `client::PublishOptions` with a default no-token state and `with_bearer_token(self, token) -> crate::Result<Self>`, plus an additive `Client::publish_with_options(url, source, options)` method.
- Keep `Client::publish(url, source)` unchanged and delegate it to the options method with the default options, so current callers remain source-compatible while callers can opt in to RFC 9725 authentication.
- Validate the token in `PublishOptions::with_bearer_token`. Reject empty or all-whitespace values and values with ASCII whitespace, control characters, non-header bytes, or any other invalid `HeaderValue` content with a static `Error::InvalidBearerToken` message. Store the credential in a redacting wrapper with a custom `Debug` implementation, and never expose the raw value through `Debug`, `Display`, tracing fields, or errors.

### 2. Apply the credential to the WHIP request lifecycle

- Thread the validated publish credential only through `whip::dial` and the shared HTTP request helper. WHEP calls continue to pass no credential.
- Attach `Authorization: Bearer <token>` as a sensitive header to the initial SDP `POST`, the resource `DELETE` when its origin is the original dialed origin, and any future WHIP request such as trickle-ICE `PATCH`. Keep `Content-Type` and `Accept` unchanged.
- Preserve the existing dial policy and `Referer` suppression. With a bearer configured, permit only same-origin redirects and return a non-secret redirect error before sending a request to another origin. Same-origin redirects may retain the header across all hops. If a resource URL is nevertheless on another origin, preserve the existing no-token teardown behavior but never attach the bearer to that `DELETE`.
- When a bearer is configured, clear URL userinfo before building each request so reqwest cannot add a `Basic` `Authorization` header alongside the bearer. Preserve URL query redaction and the existing no-token userinfo behavior.
- Keep URL/userinfo/query redaction intact and ensure HTTP transport failures, status errors, redirect failures, and token-validation failures contain no bearer value. Do not add token-bearing tracing fields.

### 3. Verification

- Add client tests for token validation and redacted `Debug`/error formatting.
- Add a WHIP session test that records the `Authorization` header on the SDP `POST` and teardown `DELETE`, proving the same token is used on both and that the existing no-token path sends no bearer header.
- Add a redirect test with separate origins, including a second-hop variant, that asserts the cross-origin destination is never requested and no bearer-bearing cross-origin teardown occurs. Keep a no-token regression for the existing redirected teardown, which remains unauthenticated.
- Run `just api-diff --deny --changed=origin/main` and `just check`; verify the focused `moq-webrtc` tests and the full CI gate.

Public API: additive `client::PublishOptions`, its bearer-token builder, an additive `Client::publish_with_options` method, and a non-secret invalid-token error variant. Wire: none.

## Closes

- [#14566](https://github.com/moq-dev/moq/issues/14566)

## Related

- [#14575](https://github.com/moq-dev/moq/issues/14575) - WHIP/WHEP URL path logging is a separate redaction issue and is not owned by this quest.

## Waiting

- Maintainer: Keep `PublishOptions` plus `publish_with_options` as the additive API (recommended) - it scopes credentials to one WHIP publish and preserves the existing `publish` convenience method; a `Publish` request struct would be a larger new call shape, while `client::Config` would unexpectedly share one credential across concurrent publishes.
  - Use a `Publish` request struct - mirrors `Pull` but adds a new public wrapper and call-site migration pressure.
  - Put the credential on `client::Config` - simpler calls but couples reusable clients to one publish credential and risks applying it to WHEP.
- Maintainer: Keep eager `Error::InvalidBearerToken` validation in the options builder (recommended) - invalid header values fail before networking and the error is static; a validated token type would add another public type for this small API.
  - Validate only when `publish_with_options` runs - fewer builder errors but allows invalid configuration to travel further and fails later.
  - Add a public validated token type - strongest construction invariant but another API object and conversion surface.
