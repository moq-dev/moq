# [XS] Enable KIO_DENY_HOST_WALL in just rs test

## Goal

`just rs test` sets `KIO_DENY_HOST_WALL=1` beside `KIO_DENY_HOST_TIMERS=1` in `rs/justfile`, and the full test run passes with it.

## Plan

- Also clear it wherever a test still clears only `KIO_DENY_HOST_TIMERS` from a spawned process (`rs/moq-cli/tests/integration/`, `rs/moq-bench/tests/host.rs`, `rs/moq-shaper/tests/cli.rs`), and document it beside `KIO_DENY_HOST_TIMERS` in `rs/AGENTS.md`.
- Rerun the census first; fix any stragglers the sibling quests missed here.

## Required

- [Mock the moq-mux clock](/quest/0.22.x-later/deny-host-wall/moq-mux-clock.md) - largest group
- [kuic wall clock](/quest/0.22.x-later/deny-host-wall/kuic-token-clock.md) - token stamping group
- [moq-auth](/quest/0.22.x-later/deny-host-wall/moq-auth.md) - auth group
- [moq-uring](/quest/0.22.x-later/deny-host-wall/moq-uring.md) - io_uring group
- [Smaller groups](/quest/0.22.x-later/deny-host-wall/small-groups.md) - remaining groups
- [Guard origin()](/quest/0.22.x-later/deny-host-wall/origin.md) - widens the guard before it turns on
