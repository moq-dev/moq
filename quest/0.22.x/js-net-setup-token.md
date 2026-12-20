# [S] Support typed binary SETUP tokens in @moq/net

## Goal

Let `@moq/net` callers present a typed binary SETUP token (`{ kind, value }`) mutually exclusive with string `tokens`, matching Rust `moq_net::setup::Token` / `Credentials::Setup` and failing when a non-zero kind negotiates `moq-lite`. Non-goals: CAT parsing or verification, provisional Token Type constants, URL `jwt` query encoding, or `AUTH` stream support for typed binary tokens.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12618](https://github.com/moq-dev/moq/issues/12618)): ✅ separate SETUP credential option mutually exclusive with string `tokens` (rejected: union inside `tokens`; closing as IETF-only).

- Add a dedicated SETUP token option on `@moq/net`'s `connect()` (`ConnectProps`) carrying `{ kind: bigint; value: Uint8Array }`, mirroring Rust's `moq_net::setup::Token` and `moq_tokio::client::Credentials::Setup`.
- Enforce mutual exclusion at `connect()` setup: fail loud if combined with string `tokens` or a URL `jwt` query parameter (and never send typed binary tokens on `AUTH` streams).
- Reuse `js/net/src/ietf/token.ts` (`Token`, `tokenIntoSetup`) and thread the SETUP token through `js/net/src/connection/connect.ts` and `js/net/src/connection/handshake.ts`.
- Fail loud if a non-zero `kind` negotiates `moq-lite` (matching `moq_net::Client::with_token`, since `moq-lite` carries no Token Type), and fail loud if a typed binary SETUP token negotiates a `moq-lite` version before `lite-07` (`!hasAuth(version)`, which drops SETUP tokens in `js/net/src/lite/connection.ts:235-236` and has no URL `jwt` fallback), with no CAT verification and no provisional type constants.
- Update `js/net/api/index.api.md` and add unit and handshake tests covering typed binary SETUP tokens, mutual exclusion with `tokens` and URL `jwt`, non-zero `kind` rejection on `moq-lite`, and pre-`lite-07` rejection.
- Note: the issue author (`mono0218`) offered to contribute a PR once the API shape is settled.

Public API: additive (`@moq/net` SETUP token type and `ConnectProps` option). Wire: none.

## Closes

- [#12618](https://github.com/moq-dev/moq/issues/12618)
