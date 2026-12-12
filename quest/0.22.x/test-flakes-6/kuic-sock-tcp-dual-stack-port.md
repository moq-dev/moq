# [S] kuic-sock: tcp_dual_stack_ephemeral_port_is_free_for_ipv4 hits EADDRINUSE under load

## Goal

`kuic-sock`'s `bind::tests::tcp_dual_stack_ephemeral_port_is_free_for_ipv4` passes in a full macOS `just ci` run. Find and fix the cause, so that `bind::tcp("[::]:0")` never fails with `Address already in use` when other processes hold IPv4 ports.

## Plan

Found by `just ci` on [moq-dev/moq#11347](https://github.com/moq-dev/moq/pull/11347) on a shared macOS host: the test panicked at `rs/kuic-sock/src/bind.rs:582` with `failed to bind IPv6 TCP listener: Address already in use (os error 48)` after 0.165 s, and it passed in the next full run.

The test makes 4,000 dual-stack ephemeral binds while other test processes bind and release ports. That suggests `bind_socket` or `listen` can return `EADDRINUSE` for an ephemeral port that another process took between the bind and `listen`, and `tcp()` does not retry with a fresh port. If so, a relay binding `[::]:0` could fail the same way. Reproduce by contending the port range from a second process, not by loading the CPU, then fix `tcp()` (and its UDP twin, if it shares the gap) at the cause.

Public API: none. Wire: none.
