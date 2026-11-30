# [S] A Python client cancelled in its body exits cleanly every run

## Goal

`py/moq-rs/tests/test_server.py::test_viewers_watch_update_and_target` passes every run: a
`moq.Client` whose body calls `session.cancel(0)` and then exits normally gets the same result
from `__aexit__` each time.

## Plan

Seen on 2026-11-30, unloaded, in `just check`'s `test py` on
[moq-dev/moq#9965](https://github.com/moq-dev/moq/pull/9965) and on `main` at `85af222e25`
(1 of 5 runs of `uv run --no-sync pytest moq-rs/tests/test_server.py -k test_viewers_watch`
in `py/`). It fails with:

```
moq-rs/moq/client.py:159: in __aexit__
    await state.session.closed()
E   moq_ffi._uniffi.moq.MoqError.Cancelled: cancelled
```

The body's `session.cancel(0)` aborts the connection (`MoqSession::teardown`,
`rs/moq-ffi/src/session.rs`). With no body exception, `Client.__aexit__` then calls
`shutdown()`, whose drain runs `connection.close()` on the already-aborted connection, and
`closed()` returns that drain's result. Whether it is `Ok` or `Cancelled` depends on whether the
abort settled first.

Decide which answer is right and make it deterministic at its cause, not in the test: either
`shutdown()` after `cancel()` reports the cancel every time, and the test expects it, or a drain
that finds the session already cancelled by its own handle reports `Ok`. The first keeps
`closed()` reporting how the session actually ended, so recommend it.

Decided 2026-11-30 (maintainer, /quest-run): ✅ keep this quest in m0 (rejected: m3, drop), because the test already fails on main.

Public API: none, unless the fix changes what `closed()` returns after `cancel()` in every
binding. Wire: none.
