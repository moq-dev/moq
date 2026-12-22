# [XS] Give kuic's mux idle timer one deadline

## Goal

The mux timer never reports a deadline in the past that firing doesn't clear.

## Plan

From the 2026-12-15 security scan (ANT-2026-UU6M60QT).

In `connection/mux/timer.rs`, `next` returns `deferred + idle`, while `poll` also needs `last_activity + idle`, which a send moves alone. In between, `rs/qmux/src/driver.rs` runs again at once. Compute the deadline in one helper for both, and assert that `next()` is later than `now` after any `poll(now)` that doesn't close the connection. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-UU6M60QT.
```
