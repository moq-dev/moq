# [S] A relay's CLI FETCH survives its upstream subscribe going idle

## Goal

`CLI FETCH rust -> js-native-bun` in `just test interop --all` never hangs
until its timeout. Find why the relay's upstream subscribe can end before the
fetched group reaches the fetcher, fix that cause in `moq-net`, and add a test
that fails without the fix.

## Plan

Seen once on [moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037)
(lite-07-wip, a local `just test interop --all`, relay log in UTC on
2026-12-01); three
`just test interop --tail` reruns of the same tree passed. The relay log
of the failed case:

- The Bun fetcher subscribed to `tail` for group 1 only
  (`start: group 1, end: group 2, Ascending`).
- The relay's upstream subscribe to the Rust publisher started, then logged
  `subscribe canceled (idle)` 40 ms later.
- The fetcher's subscription stayed open, with no group delivered, until the
  harness timed out 40 s later.

Start by reproducing with the relay pinned to one core (`taskset -c 0`) or
with a delay injected before the fetched group's frames land, then check
whether the idle cancel judges the subscription done before its one group is
delivered downstream.
[moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) reworks the
relay cache's idle cancel and refetch, so check it first; this may already be
fixed there.

Public API: none expected. Wire: none.

## Related

- [Interop and Video pass on main](/quest/m0/interop-green/README.md) - red runs on main; this case flaking would be one
