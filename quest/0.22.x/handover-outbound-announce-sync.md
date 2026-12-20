# [M] Hold idle handover predecessor until successor flushes initial announcements

## Goal

An idle replaced session's predecessor stays open until the successor has handed its initial published announcements for matching peer `ANNOUNCE_INTEREST` streams to the local transport (bounded by the existing `goaway.handover` cap without adding arbitrary timer guesses), preventing local-side premature predecessor closes on publish-only handovers.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10969](https://github.com/moq-dev/moq/issues/10969)):
- ✅ Use a patch-safe `0.22.x-later` signal: hold the predecessor only when it actually served at least one peer `ANNOUNCE_INTEREST` stream, until the successor flushes its initial announce set for matching peer `ANNOUNCE_INTEREST` streams to the local transport (bounded by the existing `goaway.handover` cap; if the peer opened no `ANNOUNCE_INTEREST` on the predecessor, close immediately as today) (rejected: adding an explicit announce-receipt ack wire message in `0.23.0-wire` / `moq-lite-08-wip`; closing and accepting local premature closes).

Implementation guidance:
- Currently `rs/moq-net/src/reconnect.rs:618-634,1551-1562` closes the predecessor as soon as `poll_idle` (zero active subscriptions/fetches) and [moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777)'s receive-side `poll_synced` are ready. For a publish-only client with no active track subscriber (only a peer announce watcher), the predecessor closes immediately before the successor even writes its `ANNOUNCE`s, causing the peer's announce consumer to see `Offline` -> `Start`.
- Scope of the local flush guarantee: `Writer::poll_flush` completes once the local transport accepts the bytes; if the successor's initial announcements queue behind other traffic on a separate QUIC connection, the predecessor's close can still arrive first on the wire. Describe, model, and test this guard honestly as enforcing local send ordering (the predecessor does not close until the successor hands its initial announcements for matching `ANNOUNCE_INTEREST` prefixes to the local transport, falling back to the existing `goaway.handover` cap if the peer never opens a matching interest on the successor).
- Extend the reconnect `klaw` checks in `rs/moq-tokio/src/connection/handover.rs` to cover outbound announce local flush before closing an idle predecessor. Run `just rs test -p moq-tokio --lib -E "test(connection::handover::)"`.
- Mirror the behavior in `@moq/net` if JS handover shares the same predecessor-close path, and add tests asserting that an idle predecessor stays open until the successor hands its initial announcements to the local transport (and falls back to `goaway.handover` when no matching interest opens).

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777) (open) lands `Connection::handover()` and receive-side `poll_synced` in `rs/moq-net/src/reconnect.rs`. Check it merged into `main`, then delete this item.

## Closes

- [#10969](https://github.com/moq-dev/moq/issues/10969)

## Related

- [Session handover](/quest/m3/session-handover.md) - prerequisite that lands in `#10777`
- [Connection credential switch](/quest/m3/connection-credential-switch.md) - relies on zero publish-only presence flaps across handovers
