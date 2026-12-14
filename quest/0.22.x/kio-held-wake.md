# [S] Avoid allocating a deferred wake list for every group open

## Goal

A single wake under `kio::hold()` needs no fresh heap allocation. Keep nested holds,
inline polling after unlock, reentrant wakes and dropped waiters working as today.

## Plan

Decided 2026-12-14 (afk, /quest-afk): measure and remove the allocation in kio,
keeping the send-credit driver's wake hold. [The send-credit port](https://github.com/moq-dev/moq/pull/11744)
found one extra allocation per viewer per group in all 12 `session_group_open`
cases, attributed by `swole sim` to `WaiterList::wake`. In `rs/kio/src/waiter.rs`
the outermost `Hold::drop` takes both vectors out of thread-local storage to
dispatch outside the borrow and drops their capacity. Check the common single
wake and burst paths without retaining unbounded per-thread storage. Compare
the same cases and kio waiter benches, and run the kuic performance checks.

Public API and wire unchanged.
