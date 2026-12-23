# [M] Rename AUTH_OK to AUTH_GRANT and allow unsolicited connection grants in moq-lite-08-wip

## Goal

On `moq-lite-08-wip`, a client discovers a broadcast its `moq-net` server already announced one round trip after connecting, down from two, by sending an unsolicited `AUTH_GRANT` for its connection credential on bidi stream `0x7` at session start. `moq-lite-07` stays unchanged (keeping two round trips).

## Plan

Found by [moq-dev/moq#11530](https://github.com/moq-dev/moq/pull/11530). That PR sends a non-routing client's first `ANNOUNCE_REQUEST` at 0 RTT, but measured end to end (`rs/moq-net/tests/integration/startup_rtts.rs`, 100 ms RTT, `moq-lite-07`) discovery still takes 200 ms. The server reads the request only after `publish.auth.poll_setup_answered` resolves (`RouteStream`'s `Reading::Setup` in `rs/moq-net/src/lite/subscriber/route_stream.rs`), which waits for the client's `AUTH_OK` to the server's own connection credential. The client sends that `AUTH_OK` when the server's `AUTH` reaches it at 1 RTT, so it lands at 1.5 RTT. Removing that wait in an experiment brought discovery to 100 ms. The wait keeps a server's answer from advertising, and then ending, claims outside the grant the client gives it (`Answer::new` in `rs/moq-net/src/lite/publisher/routed.rs`).

Decided 2026-12-18 (maintainer, `/quest-run`): ✅ in `moq-lite-08-wip`, rename
`AUTH_OK` to `AUTH_GRANT` and allow either endpoint to send an unsolicited
connection-credential `AUTH_GRANT` (or `AUTH_ERROR` + FIN) on bidi stream `0x7`
at session start without waiting for an empty `AUTH` request, keeping `0x7`
non-empty `AUTH(token)` presentation/withdrawal intact and leaving `moq-lite-07`
unchanged (rejected: adding a new unidirectional stream type; keeping `AUTH_OK`
name; answering before the verdict on `lite-07`; keeping two round trips and
dropping the quest). Moved to `quest/0.23/` alongside the other `moq-lite-08-wip`
quests.

Update `startup_rtts.rs` to verify 1 RTT discovery on `moq-lite-08-wip` (leaving
`moq-lite-07`'s 2 RTT behavior intact). Along with the `AUTH_OK` → `AUTH_GRANT`
rename in Rust (`rs/moq-net`) and JS (`js/net`), update the auth sections of
`drafts/draft-lcurley-moq-lite.md` and the `AUTH_OK` references in dependent
quests (`quest/0.24/regrant-route-recheck.md` and `quest/parked/peer-grant-bound.md`).

Public API: none. Wire: `moq-lite-08-wip` and its draft (`drafts/draft-lcurley-moq-lite.md`), plus Rust (`rs/moq-net`) and JS (`js/net`) parity.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default](/quest/0.23/kixel-net/lite-08-and-defaults.md) - re-adds `moq-lite-08-wip` version and ALPN plumbing after the `0.22.0` revert
