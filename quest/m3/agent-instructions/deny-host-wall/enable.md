# [XS] Enable KIO_DENY_HOST_WALL in just rs test

## Goal

`just rs test` sets `KIO_DENY_HOST_WALL=1` beside `KIO_DENY_HOST_TIMERS=1` in `rs/justfile`, and the full test run passes with it.

## Plan

- Also clear it wherever a test clears `KIO_DENY_HOST_TIMERS` from a spawned process.
- Rerun the census first; fix any stragglers the sibling quests missed here.

## Required

- [Mock the moq-mux clock](/quest/m3/agent-instructions/deny-host-wall/moq-mux-clock.md) - largest group
- [kuic wall clock](/quest/m3/agent-instructions/deny-host-wall/kuic-token-clock.md) - token stamping group
- [moq-auth](/quest/m3/agent-instructions/deny-host-wall/moq-auth.md) - auth group
- [moq-uring](/quest/m3/agent-instructions/deny-host-wall/moq-uring.md) - io_uring group
- [Smaller groups](/quest/m3/agent-instructions/deny-host-wall/small-groups.md) - remaining groups
- [Guard origin()](/quest/m3/agent-instructions/deny-host-wall/origin.md) - widens the guard before it turns on
