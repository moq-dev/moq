# [M] A panic inside moq-tokio's connection internals fails callers instead of panicking them

## Goal

After a moq-tokio QUIC connection driver panics, every client-side caller
(`Connecting`, the connection, its streams) gets the connection's terminal
error instead of panicking in its own task, and the connection still closes
to the peer when its last handle drops. Two background tasks
[moq-dev/moq#7360](https://github.com/moq-dev/moq/pull/7360) left out are
supervised by its rule: a panic in a listener's certificate reload watcher
(`tls::Reload`) fails `Listener::accept` like a dead endpoint, and a panic
in a qmux session's driver ends that session with an error and is counted.

## Plan

Decided 2026-10-31 (user, /quest-plan of the follow-ups from the 2026-10-31 /quest-complete run), from [moq-dev/moq#7360](https://github.com/moq-dev/moq/pull/7360) (merged),
which finished the task-supervision quest.

[moq-dev/moq#7360](https://github.com/moq-dev/moq/pull/7360) wakes a dead driver's waiters and isolates each handshake in
`Server`'s shared accept queue, but keeps the connection mutex fail-fast
(`rs/moq-tokio/src/quic/driver/mutex.rs`, `lock()` unwraps). So on the
server every accessor runs isolated, while a client's `Connecting` or
stream call that touches the poisoned lock panics in the application's task;
each caller would have to isolate it. And `ConnectionRef::drop`
(`rs/moq-tokio/src/quic/driver/connection.rs:808` at be39188000) skips the implicit close
when the lock is poisoned, so the peer waits for its idle timeout.

Record the panic as the connection's terminal error once, where the
driver's isolation catches it, and have every accessor (`Connecting`, the
connection, its streams) check that error before locking instead of reading
the poisoned state. [moq-dev/moq#7360](https://github.com/moq-dev/moq/pull/7360) tried per-accessor poison recovery
([34c7666147](https://github.com/moq-dev/moq/commit/34c7666147)) and reverted it because later handshake steps stayed
exposed; a single terminal error checked before locking avoids that. Not
chosen: keeping the mutex fail-fast and documenting that client callers must
isolate, since that leaves those callers panicking, which the Goal rules out.

For the drop: send the close from the terminal-error path (the driver's
isolation) rather than from the last handle, so a poisoned lock doesn't
matter.

`tls::Reload` now lives in `rs/moq-crypto/src/tls/mod.rs` and, since
[moq-dev/moq#11349](https://github.com/moq-dev/moq/pull/11349), reloads on a
thread its file watch owns instead of a `runtime::spawn` task, so there is no
reload task left to isolate (see `## Waiting`).
These two spawns were planned on 2026-10-30 (maintainer) in a separate
certificate-reload quest, folded in here on 2026-11-02 since both quests
named them: the reload watcher's panic surfaces as an error from
`Listener::accept`, as [moq-dev/moq#7360](https://github.com/moq-dev/moq/pull/7360)
does for a dead QUIC endpoint.
[moq-dev/moq#7494](https://github.com/moq-dev/moq/pull/7494) (merged) folded qmux's reader, writer, and
WebSocket pump tasks into one caller-spawned `qmux::Driver` per session, so
qmux spawns nothing and the only task left is the one moq-tokio's
`spawn_qmux` (`rs/moq-tokio/src/lib.rs:114`) starts with a plain
`runtime::spawn`. Wrap both spawns in `crate::panic::isolate`; qmux needs
no isolate of its own. Add a regression per class that injects a panic, as
[moq-dev/moq#7360](https://github.com/moq-dev/moq/pull/7360)'s `driver_panic_fails_connecting` does.

Public API: none expected (behavior only); a new `Error` variant for a
panicked driver if one is needed. Wire: none.

## Waiting

- Maintainer: since [moq-dev/moq#11349](https://github.com/moq-dev/moq/pull/11349), every TLS reload (server certificates, client certificate, roots) runs on a plain thread its moq-crypto file watch owns (`Worker` in `rs/moq-crypto/src/tls/watch.rs`), not a Tokio task, so a reload panic can no longer fail `Listener::accept` through `crate::panic::isolate`; today it ends that thread, silently stopping that config's reloads. Recommend dropping the reload half of the Goal and instead catching a panicking reload in that worker's loop, logging it, keeping the last valid certificates, and staying alive for the next change; the qmux half is unchanged.
