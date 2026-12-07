# [M] Wait for successor outbound announcements before closing idle handover predecessor

## Goal

An idle replaced session's predecessor stays open until the successor has delivered its published announcements to the peer (bounded by the existing `goaway.handover` cap without adding arbitrary timer guesses), preventing `Offline` -> `Start` flaps for publish-only handovers.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10969](https://github.com/moq-dev/moq/issues/10969)):
- ✅ Use a patch-safe `0.22.x-later` signal: hold the predecessor only when it actually served at least one peer `ANNOUNCE_INTEREST` stream, until the successor answers the peer's matching `ANNOUNCE_INTEREST` initial set (bounded by the existing `goaway.handover` cap; if the peer opened no `ANNOUNCE_INTEREST` on the predecessor, close immediately as today) (rejected: adding an explicit announce-receipt ack wire message in `0.23.0-wire` / `moq-lite-08-wip`; closing and accepting publish-only flaps).

Implementation guidance:
- Currently `rs/moq-net/src/reconnect.rs:618-634,1551-1562` closes the predecessor as soon as `poll_idle` (zero active subscriptions/fetches) and [moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777)'s receive-side `poll_synced` are ready. For a publish-only client with no active track subscriber (only a peer announce watcher), the predecessor closes before the successor's `ANNOUNCE`s land, causing the peer's announce consumer to see `Offline` -> `Start` (violating `quest/m3/connection-credential-switch.md:9-10,49-50` and `quest/m3/session-handover.md:72`).
- Track whether the predecessor served any peer `ANNOUNCE_INTEREST` prefixes (and their prefixes/matched state), and require the successor to have flushed its initial announce set for those matching interests before `Predecessor::poll_idle` starts closing, falling back cleanly to the existing `goaway.handover` cap if the peer never re-subscribes on the successor.
- Update the `verify-reconnect` TLA+ model (`rs/moq-net/verify/reconnect/Handover.tla`) to cover outbound announce sync before `IdleClose` and run TLC per `.agents/skills/verify-reconnect/SKILL.md`.
- Mirror the behavior in `@moq/net` if JS handover shares the same predecessor-close path, and add an integration test verifying a publish-only handover produces zero `Offline` -> `Start` flaps on a peer announce consumer.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777) lands `handover()` and receive-side `poll_synced` in `rs/moq-net/src/reconnect.rs`. Check it merged into `main`, then delete this item.

## Closes

- [#10969](https://github.com/moq-dev/moq/issues/10969)

## Related

- [Session handover](/quest/m3/session-handover.md) - prerequisite landed by `#10777`
- [Connection credential switch](/quest/m3/connection-credential-switch.md) - relies on zero publish-only presence flaps across handovers
