# [S] Keep rotated tokens on moq-transport pending until peer verdict instead of NotSupported

## Goal

Rust `Tokens::watch`/`answered()` (`rs/moq-net`) and `@moq/net` `watch`/`answered()` (`js/net`) stop mapping a rotated token carried on `moq-transport` requests directly to `NotSupported`/`Unsupported`, instead keeping it unanswered until the relevant peer response confirms or refuses it, and reserving `NotSupported` for tokens the session cannot carry.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10954](https://github.com/moq-dev/moq/issues/10954)):
- ✅ Plan in `0.22.x-later` (rejected: closing and letting `connection-credential-switch.md` needlessly redial `moq-transport` sessions on token rotation).

Implementation guidance:
- [moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865) (merged at `8fde00537b`) already carries the rotated session credential on `moq-transport` requests (`SUBSCRIBE`, `FETCH`, `TRACK_STATUS`, `SUBSCRIBE_NAMESPACE`, `REQUEST_UPDATE`).
- Currently `rs/moq-net/src/auth/tokens.rs:368,547,652` maps `Ok(Answer::Requests)` directly to `Err(Error::Stream(StreamError::NotSupported))` in both `Configured::verdict` (`answered()`) and `held_status` (`Tokens::watch`), and `js/net/src/connection/tokens.ts:234` does the same (`entry.answer = auth.inband ? null : new Unsupported()`).
- Do **not** mark a rotated token accepted simply when sent: on `moq-transport`, a relay can refuse an expired replacement token on `SUBSCRIBE_NAMESPACE` (or another request) while the request continues under the old credential. Keep a carried replacement token pending/unanswered until a peer response settles its verdict (accepted or refused), and report `NotSupported`/`Unsupported` only when the session cannot carry the token (such as `lite-05`/`lite-06`, or extra tokens `tokens[1..]` if `moq-transport` only carries the primary session credential).
- Settle the verdict only from a response whose outcome depends on the replacement token. Where the peer answers regardless of it (for example a relay's `REQUEST_OK` to `REQUEST_UPDATE` sent before token verification finishes, or a `SUBSCRIBE_NAMESPACE` acknowledgement while the old grant still covers the request), leave the token unanswered rather than inferring acceptance; a caller that needs a confirmed verdict there uses [Connection credential switch](/quest/m3/connection-credential-switch.md)'s reconnect.
- Update both Rust `rs/moq-net` and TypeScript `js/net` together per `AGENTS.md` Cross-Package Sync.
- Add Rust and JS unit tests covering a rotated token carried on `moq-transport` requests (pending before response, accepted on peer confirmation, refused when rejected by the relay, and `NotSupported` for uncarried extra tokens or `lite-05`/`lite-06`).

Public API: none (behavior fix on existing `Tokens` status). Wire: none.

## Closes

- [#10954](https://github.com/moq-dev/moq/issues/10954)

## Related

- [moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865) - prerequisite (merged) landing session-credential renewal on `moq-transport` requests
- [Connection credential switch](/quest/m3/connection-credential-switch.md) - avoids needless `moq-transport` redials once this lands
