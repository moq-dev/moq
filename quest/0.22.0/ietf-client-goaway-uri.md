# [XS] moq-transport servers refuse a client GOAWAY naming a new session

## Goal

A moq-transport server that receives a GOAWAY on the control stream with a
non-empty New Session URI closes the session with `PROTOCOL_VIOLATION`.
Rust already does this on request streams (`GoAways::receive` in
`rs/moq-net/src/ietf/request_stream.rs`), and JS does it on both kinds of
stream. Today Rust's control stream (`ReadGoaways::poll_read` in
`rs/moq-net/src/ietf/session.rs`) records the URI without checking the
role.

## Plan

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9772](https://github.com/moq-dev/moq/issues/9772)):

- ✅ Fix only this case and decline the issue's other three (rejected:
  fixing all four; dropping all four). Under AGENTS.md's rule to skip IETF
  requirements with no behavioral benefit:
  - An empty Track Name routes like any other name, and moq-lite accepts it.
  - A SETUP PATH without a leading slash resolves to the same auth root,
    because `Token::new` strips one `/`.
  - A server never reads AUTHORITY.
- Close with `PROTOCOL_VIOLATION`, not `ROLE_VIOLATION`, per
  [ietf-draft23-default](/quest/m4/ietf-draft23-default.md)'s 2026-11-20
  decision.
- m3: a small fix to shipped Rust behaviour. JS needs no change.

Guidance: check `!self.client && !msg.new_session_uri.is_empty()` after the
`request_id` match. Add a test next to the existing `ReadGoaways` tests. Add
"a client GOAWAY naming a new session" to the session-closing violations
listed in `doc/concept/standard.md`.

## Closes

- [#9772](https://github.com/moq-dev/moq/issues/9772) - draft 23 violations the relay keeps the session open for
