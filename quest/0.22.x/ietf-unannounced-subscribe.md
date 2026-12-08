# [M] Direct unannounced SUBSCRIBE, FETCH, and TRACKS on moq-transport

## Goal

A `moq-net` (Rust) and `@moq/net` (JS) subscriber can issue `SUBSCRIBE`, `FETCH`, and `TRACKS` directly for a named broadcast path over `moq-transport` even when the peer sent no `PUBLISH_NAMESPACE` and refuses `SUBSCRIBE_NAMESPACE` (such as stock MediaMTX), without waiting for `kixel-net` or breaking public `0.22.x` APIs.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split direct unannounced `moq-transport` `SUBSCRIBE`/`FETCH` out of [single-session moq-net](/quest/m3/kixel-net/single-session.md) as an unblocked standalone quest in `0.22.x` because stock `moq-transport` interop does not require `kixel-net` or a 6-language FFI break (rejected: keeping it blocked behind `kixel-net`).

Steps:
- Allow a `moq-net` (`rs/moq-net`) and `@moq/net` (`js/net`) consumer talking to a `moq-transport` peer to target a named broadcast path directly when no announcement arrived (and when `SUBSCRIBE_NAMESPACE` is unsupported or refused), using additive options/entry points safe under `phase = "additive"`.
- Update `moq-cli` and `doc/` Standards page to remove the `0.22.0` announcements-required limitation once direct unannounced `SUBSCRIBE` works, and delete [ietf-require-announcements-doc](/quest/m3/ietf-require-announcements-doc.md) (closing `#10674`) in the same PR if it is still open.
- Add Rust and JS integration tests verifying direct unannounced `SUBSCRIBE` and `FETCH` against a `moq-transport` server that emits no `PUBLISH_NAMESPACE` and refuses `SUBSCRIBE_NAMESPACE`. Run `just check` and `just test interop --all`.

Public API: additive (patch-safe in `0.22.x`). Wire: none (standard `moq-transport` behavior).

## Related

- [Single-session moq-net](/quest/m3/kixel-net/single-session.md) - broader pluggable per-request routing refactor in `0.23`
- [Document announcements requirement](/quest/m3/ietf-require-announcements-doc.md) - `0.22` Standards page caveat this removes
