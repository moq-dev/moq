# [S] The uring steady-state send test counts only its own thread's allocations

## Goal

`moq-uring::allocations steady_state_sends_do_not_allocate` passes reliably under a loaded `just check`, fixed at the cause, while it still fails when the send path itself allocates.

## Plan

Seen once in a full `just check` on [moq-dev/moq#9984](https://github.com/moq-dev/moq/pull/9984), which doesn't touch `rs/moq-uring`:

```
panicked at rs/moq-uring/tests/allocations.rs:109:5:
assertion `left == right` failed: staging 1000 four-datagram sends allocated
  left: 2
 right: 0
```

`just rs test -p moq-uring --test allocations` then passed 3 of 3 alone.

The likely cause is that `CountingAlloc` counts through a process-global `ENABLED` flag, so any other thread that allocates inside a counting window, such as the test harness or a worker helper, adds to `stage_allocs`. Reproduce first without loading the host: for example, spawn a thread in the test that allocates in a loop, and confirm it fails the assertion. Then count per thread, for example with a const-initialized `thread_local!` `Cell<bool>`, which never allocates. Before doing that, confirm that the staging path runs on the thread that calls `block_on`, so that a per-thread count still catches an allocation in the send path.
