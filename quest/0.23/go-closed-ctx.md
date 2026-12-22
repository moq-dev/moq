# [XS] Stop Go's Session.Closed(ctx) from closing the session

## Goal

When `ctx` ends during `Session.Closed(ctx)`, only the wait ends: it returns `ctx.Err()` and the session stays connected, as `StateChanged(ctx)` and Python's `closed()` already behave. `Session.Cancel(code)` and `Shutdown()` are the ways to end a session.

## Plan

`go/wrapper/session.go` passes `s.abort` as the bridge's cancel action. Pass nil instead, and delete `abort` if nothing else uses it.

Code that relied on the teardown must now cancel explicitly, or it leaks the session until a garbage collection:
- `Server.Serve` (`go/wrapper/server.go`) promises that ending `ctx` closes its sessions, so call `session.Cancel(0)` once the wait returns.
- The accept loops in `go/wrapper/example_test.go` and `go/wrapper/reconnect_test.go`.
- The "Context cancellation" and "Closing" notes in `doc/lib/go/index.md`, and the doc comment on `Closed`.

Test that a timed-out `Closed` leaves a session that still delivers a frame, and that cancelling `Serve`'s context still ends its sessions at the client.

Public API: no signature change; the behavior breaks callers that cancelled `ctx` to disconnect, so list it in the PR's `## Impact`. Wire: none.

## Closes

- [#12939](https://github.com/moq-dev/moq/issues/12939)
