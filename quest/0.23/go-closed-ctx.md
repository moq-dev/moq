# [XS] Stop Go's Session.Closed(ctx) from closing the session

## Goal

When `ctx` ends during `Session.Closed(ctx)`, only the wait ends: it returns `ctx.Err()` and the session stays connected, as `StateChanged(ctx)` and Python's `closed()` already behave. `Session.Cancel(code)` and `Shutdown()` are the ways to end a session.

## Plan

Decided 2026-12-22 (maintainer): ✅ when `ctx` ends on `Session.Closed(ctx)`, end only the wait and leave the session connected (rejected: keeping current behavior where cancelling `ctx` tears down the session).

`go/wrapper/session.go` passes `s.abort` as the bridge's cancel action. Pass nil instead, and delete `abort` if nothing else uses it.

The break is silent: existing callers still compile, and any caller that cancelled `ctx` to tear down the session will leak it until garbage collection unless it cancels explicitly. Update every in-repo caller and document the migration:
- `Server.Serve` (`go/wrapper/server.go:276`) promises that ending `ctx` closes its sessions, so call `session.Cancel(0)` once the wait returns.
- The accept loops in `go/wrapper/example_test.go:242` and `go/wrapper/reconnect_test.go:57`.
- The "Context cancellation" and "Closing" notes in `doc/lib/go/index.md`, `go/wrapper/MIGRATE.md`, and the doc comment on `Closed`.

Test that a timed-out `Closed` leaves a session that still delivers a frame, and that cancelling `Serve`'s context still ends its sessions at the client.

Public API: no signature change; silent behavior break for callers that cancelled `ctx` to disconnect, so list it in the PR's `## Impact` and `go/wrapper/MIGRATE.md`. Wire: none.

## Closes

- [#12939](https://github.com/moq-dev/moq/issues/12939)
