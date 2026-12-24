# [M] Hold idle handover predecessor until successor flushes initial announcements

## Goal

An idle replaced session's predecessor stays open until the successor has handed its initial published announcements for matching peer `ANNOUNCE_INTEREST` streams to the local transport (bounded by the existing `goaway.handover` cap without adding arbitrary timer guesses), preventing local-side premature predecessor closes on publish-only handovers.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10969](https://github.com/moq-dev/moq/issues/10969)):
- ✅ Use a patch-safe `0.22.x-later` signal: hold the predecessor only when it actually served at least one peer `ANNOUNCE_INTEREST` stream, until the successor flushes its initial announce set for matching peer `ANNOUNCE_INTEREST` streams to the local transport (bounded by the existing `goaway.handover` cap; if the peer opened no `ANNOUNCE_INTEREST` on the predecessor, close immediately as today) (rejected: adding an explicit announce-receipt ack wire message in `0.23.0-wire` / `moq-lite-08-wip`; closing and accepting local premature closes).

Implementation guidance:
- Since [the session handover](https://github.com/moq-dev/moq/pull/12999), `rs/moq-net/src/reconnect.rs` and `js/net/src/connection/reload.ts` close the predecessor as soon as it is idle (`poll_idle`, zero active subscriptions/fetches) and the successor's received announcements have synced. For a publish-only client with no active track subscriber (only a peer announce watcher), the predecessor closes immediately before the successor even writes its `ANNOUNCE`s, causing the peer's announce consumer to see `Offline` -> `Start`. `@moq/net` avoids that by counting any announcement it made as work, so the predecessor lasts its whole window (`#announce` in `js/net/src/lite/publisher.ts`, `#announced` in `js/net/src/ietf/publisher.ts`): replace that hold with this quest's signal.
- Scope of the local flush guarantee: `Writer::poll_flush` completes once the local transport accepts the bytes; if the successor's initial announcements queue behind other traffic on a separate QUIC connection, the predecessor's close can still arrive first on the wire. Describe, model, and test this guard honestly as enforcing local send ordering (the predecessor does not close until the successor hands its initial announcements for matching `ANNOUNCE_INTEREST` prefixes to the local transport, falling back to the existing `goaway.handover` cap if the peer never opens a matching interest on the successor).
- Extend the reconnect `klaw` checks in `rs/moq-tokio/src/connection/handover.rs` to cover outbound announce local flush before closing an idle predecessor. Run `just rs test -p moq-tokio --lib -E "test(connection::handover::)"`.
- Mirror the behavior in `@moq/net` (`#retireSynced`), and add tests asserting that an idle predecessor stays open until the successor hands its initial announcements to the local transport (and falls back to `goaway.handover` when no matching interest opens).

Public API: none. Wire: none.

## Closes

- [#10969](https://github.com/moq-dev/moq/issues/10969)

## Related

- [Connection credential switch](/quest/0.24/connection-credential-switch.md) - relies on zero publish-only presence flaps across handovers
