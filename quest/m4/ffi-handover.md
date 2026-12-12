# [S] Bindings hand a session over on request

## Goal

`moq-ffi`'s `MoqSession` gains `handover()`, forwarding to
`moq_tokio::Connection::handover()` on a client connection and doing nothing
on a session a server accepted, with every SDK wrapper exposing it, so a
binding user can move a live session to a fresh one without a gap as Rust and
JS callers can.

## Plan

Decided 2026-12-05 (maintainer, `/quest-plan` of
[the session handover](/quest/m3/session-handover.md)): ✅ leave the bindings
out of the handover until a binding user needs it, as AGENTS.md's
Cross-Package Sync asks, and log it here (rejected: adding it to every
language in the handover's PR). A `MoqTokens` change already hands over
through moq-tokio once [the credential switch](/quest/m3/connection-credential-switch.md)
lands, so this is for callers with another reason to move.

Mirror the Rust shape: synchronous, fire-and-forget, coalescing, and a no-op
while disconnected (`rs/moq-ffi/src/session.rs`, beside `shutdown`). Update
every wrapper and its tests together.

Public API: additive `MoqSession::handover()` and its wrappers. Wire: none.

## Required

- [Session handover](/quest/m3/session-handover.md) - the moq-tokio method this forwards to
