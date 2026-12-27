# [S] Revert #14496 (URL redaction, extract_jwt, @moq/auth renew) and harden RTSP and qmux redaction

## Goal

Revert `#14496` (`c5697d3d84`) across Rust, TypeScript, and all six FFI language bindings before the next `release` cut, removing its `RedactedUrl::Display` heap-clone regression, top-level `extract_jwt` exports across eight languages, and `@moq/auth` `renew()` (with its 1 Hz polling loop, silent error swallowing, duplicate-`exp` bypass, and past-expiry renewal scheduling). While doing so, keep and harden internal `rs/moq-rtsp` URL redaction (so reverting `#14496` neither reintroduces pre-`#14496`'s `user:pass@`/`#fragment` leaks nor keeps `#14496`'s comma/separator leaks) and fix `#14358`'s WebSocket URL redaction bypass in `@moq/qmux`.

Non-goals: keeping `extract_jwt`, `RedactedUrl::to_url`, or `@moq/auth` `renew()` in `0.22` (all punted to `0.23`), or reverting `#14510` (`42e598355f`, publisher-cap grant recheck).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ full revert of `#14496` and punt URL helpers + `renew()` to `0.23`, fixing `#14358`'s `@moq/qmux` redaction separately in `0.22` (rejected: partial revert keeping internal `redact_url`; fixing `#14496` in place). `#14496` is unreleased (`main`-only), so reverting removes zero published APIs.

Steps:

1. **Revert `c5697d3d84` (`#14496`) public APIs across Rust, JS, and all 6 FFI bindings**:
   - Revert Rust (`moq-net`, `moq-tokio`, `moq-auth`, `moq-hls`, `moq-relay`, `moq-ffi`), TypeScript (`js/net`, `js/auth`), and wrappers (`py/`, `go/`, `swift/`, `kt/`, `cpp/`, `c/`).
   - Resolve the single post-`#14496` overlap in `rs/moq-auth/src/client.rs` (from `#14510`, `42e598355f`), keeping `#14510`'s publisher-cap recheck intact while restoring zero-alloc `RedactedUrl::Display`.
   - Do not re-add the deleted `quest/0.22.x/credential-url-redact-and-renew.md` file, and preserve `/quest/0.23/refuse-url-jwt-with-tokens.md`'s updated migration note.
2. **Harden internal `rs/moq-rtsp/src/error.rs` redaction (do not regress to pre-`#14496` `?`-only stripping)**:
   - Pre-`#14496` `redact` only stripped `?query`, leaving `user:pass@` and `#fragment` unredacted; `#14496` fixed those via `moq_net::redact_url` but introduced comma-in-query and multi-comma/semicolon leaks (`rs/moq-rtsp/src/error.rs:72-90`).
   - Keep `rs/moq-rtsp/src/error.rs` self-contained (using `url::Url` + stripping username/password/query/fragment directly, without depending on `#14496`'s reverted `moq_net::redact_url`), split only before the first `?`/`#` boundary, and scan every `://` occurrence across `,`, `;`, whitespace, and quotes.
   - Keep `#14496`'s userinfo/fragment tests and add regression tests for `rtsp://u:pw@cam/live`, `rtsp://cam/live?token=a,https://secret.example/k`, `rtsp://cam/a,foo,rtsp://u:pw@cam/b`, and `rtsp://cam/a;rtsp://u:pw@cam/b`.
3. **Fix `#14358`'s WebSocket URL redaction bypass (`js/qmux/src/web-socket-stream.ts:185-206`)**:
   - Remove the early `if (!origin) return detail;` bail-out so adopted `WebSocketStream` instances (whose `this.url` is `""`) still strip credentials/query strings from URLs appearing in error details.
   - Redact URL tokens containing spaces or delimiters safely so `?jwt=...` or `user:pass@` cannot leak past a space in a URL path.
   - Add regression tests in `js/qmux/src/web-socket-stream.test.ts` covering adopted sockets (`url: ""`) and space-containing URL paths with `?jwt=secret`.

Validation:

- Run `just js fix`, `just js test`, `just rs fast moq-rtsp`, `just test interop --all`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.
- Verify `rs/moq-rtsp` redacts userinfo, queries, fragments, and multi-delimiter URLs, and `RedactedUrl::Display` performs zero heap `Url` cloning.

Public API: removes unreleased `main`-only Rust, JS, and FFI exports from `#14496` before publication (patch-safe against `origin/release`). Wire: none.

## Related

- [Revert unreleased JS SDK APIs](/quest/0/revert-js-unreleased-apis.md) - touches `js/net/api/index.api.md`
- [Redesign URL redaction and cross-language JWT renewal in 0.23](/quest/0.23/url-redaction-and-auth-renew.md) - `0.23` successor for `#14496`
- [Refuse combining URL ?jwt= with configured tokens](/quest/0.23/refuse-url-jwt-with-tokens.md) - `0.23` URL `?jwt=` policy
