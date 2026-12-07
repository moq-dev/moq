# [S] Debug moq-relay fits Windows's 1 MiB main stack

## Goal

A debug `moq-relay` on native Windows accepts a publisher and a browser viewer
without overflowing the main thread's 1 MiB stack, by shrinking or boxing the
oversized futures rather than raising the stack size.

Non-goals: raising the Windows linker stack size, release-build tuning, or
changing relay behavior.

## Plan

- Found by the 2026-12-04 agent discovery audit: two agents following
  `doc/setup/dev.md` on Windows independently hit `thread 'main' has overflowed
  its stack` in debug `moq-relay.exe` as soon as a publisher connected (3 of 3
  runs at `0681f842db`), and both worked around it with
  `-C link-arg=/STACK:8388608`.
- Same class as `moq` itself, fixed by
  [moq-dev/moq#10563](https://github.com/moq-dev/moq/pull/10563): follow its
  approach (decided there: box, don't raise the stack) and its regression test,
  `rs/moq-cli/tests/integration/stack.rs`.
  The native Windows test failures in `moq-mux` and `moq-cli` were fixed separately
  (finished in [moq-dev/moq#10663](https://github.com/moq-dev/moq/pull/10663));
  none of them covered `moq-relay`.
- The relay's own 1 MiB test, `rs/moq-relay/tests/integration/stack.rs`,
  stops at readiness, so it misses the overflow. Extend it to connect a
  publisher (and a subscriber) before shutdown, with the listeners `just dev`
  enables and the clients on their own runtime so the 1 MiB thread runs only
  the relay, reproduce the overflow there, and let the failing frame decide
  what to box. Measure with `size_of_val` /
  `clippy::large_futures` and box at the oversized boundaries.
- Verify on Windows with the `just dev` demo path: relay, `just pub bbb`, and a
  browser watch page, on a debug build.

Public API: none. Wire: none.

## Hosts

- windows - only Windows's 1 MiB main stack overflows

## Related

- [Agent discovery audit](/quest/0.22.x-later/agent-discovery-audit.md) - found this
