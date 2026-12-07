# [S] Report accepted status for rotated tokens carried on moq-transport requests

## Goal

Rust `Tokens::watch`/`answered()` (`rs/moq-net`) and `@moq/net` `watch`/`answered()` (`js/net`) report accepted (not `NotSupported`/`Unsupported`) for a rotated token carried on a `moq-transport` session's requests, reserving `NotSupported` for tokens nothing can carry.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10954](https://github.com/moq-dev/moq/issues/10954)):
- ✅ Plan in `0.22.x-later` waiting on [moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865) (rejected: closing and letting `connection-credential-switch.md` needlessly redial `moq-transport` sessions on token rotation).

Implementation guidance:
- Currently `rs/moq-net/src/auth/tokens.rs:362-363,525,629-630` maps `Ok(Answer::Requests)` directly to `Err(Error::Stream(StreamError::NotSupported))` in both `Configured::verdict` (`answered()`) and `held_status` (`Tokens::watch`), and `js/net/src/connection/tokens.ts:234` does the same (`entry.answer = auth.inband ? null : new Unsupported()`).
- Once [moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865) lands session-credential renewal on `moq-transport` requests (`SUBSCRIBE`, `FETCH`, `TRACK_STATUS`, `SUBSCRIBE_NAMESPACE`, `REQUEST_UPDATE`), update both Rust `rs/moq-net` and TypeScript `js/net` (per `AGENTS.md` Cross-Package Sync) so a rotated token carried on requests reports accepted rather than `NotSupported`/`Unsupported`.
- Check the multi-token edge case against `#10865`: if `Tokens::set([A, B])` sets multiple tokens on `moq-transport` and only the primary session credential rides requests, ensure uncarried extra tokens (`tokens[1..]`) still report `NotSupported`.
- Add Rust and JS unit tests covering rotated token status on `moq-transport` (single token and multi-token) vs `lite-05`/`lite-06` (which still report `NotSupported`).

Public API: none (behavior fix on existing `Tokens` status). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865) lands session-credential renewal on `moq-transport` requests. Check it merged into `main`, then delete this item.

## Closes

- [#10954](https://github.com/moq-dev/moq/issues/10954)

## Related

- [moq-dev/moq#10865](https://github.com/moq-dev/moq/pull/10865) - prerequisite landing session-credential renewal on `moq-transport` requests
- [Connection credential switch](/quest/m3/connection-credential-switch.md) - avoids needless `moq-transport` redials once this lands
