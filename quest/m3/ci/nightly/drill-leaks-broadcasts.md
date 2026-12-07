# [S] The backpressure drill fails again under the subscriber-leaks-broadcasts mutation

## Goal

`just test drill-sensitivity subscriber-leaks-broadcasts` passes again:
`cancel_under_backpressure_releases_the_reader::loopback` fails when a
subscribing session's end no longer releases the broadcasts it fed. Deleting the
mutation or loosening its `expect` is not a fix.

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`): `cancel_under_backpressure_releases_the_reader::loopback still
passed with 'subscriber-leaks-broadcasts' applied`, beside the existing
[fills-never-asked](/quest/m3/ci/nightly/drill-fills-never-asked.md) miss.
Reproduced locally in 85 s with
`nix develop --command just test drill-sensitivity subscriber-leaks-broadcasts`.
A `git bisect` over that command from `01c79c6a8a` (detects it) landed on
`0681f842db`, [moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595)
("finalize moq-lite-07 and make it the default"). The drill now runs on
`moq-lite-07` instead of an older default.

The mutation (`test/drill/mutations/subscriber-leaks-broadcasts.patch`) only
touches `rs/moq-net/src/lite/subscriber.rs`: it stops `SubscriberDriver`'s end
from closing sources, keeps each `PrefixRun`'s `Announced` and each
`SourceServe`'s `SourceGuard` alive, and empties `TrackServe::close_if_ending`.
On lite-07 something else still closes the cancelled reader's broadcast. Find
what:

- A lite-07-only path that releases the source, such as a route retracted by the
  session's node or link ending, or a lite-07 announce teardown outside
  `PrefixRun`. Extend the mutation to remove it too, keeping
  `expect: the cancelled subscriber's broadcast never closed`.
- A real second owner that makes the leak impossible on lite-07. Then the
  mutation no longer describes a reachable bug: retarget it to the path that
  now owns the release, and record why in the patch header.

If the drill shows a release bug in #10595, fix it in moq-net here, along with
`js/net` if the JS subscriber has the same bug.

Public API: none. Wire: none.

## Related

- [The cluster drill misses fills-never-asked](/quest/m3/ci/nightly/drill-fills-never-asked.md) -
  the other mutation `Tests (test drill-sensitivity)` misses
- [Drill sensitivity coverage](/quest/m3/drill-sensitivity-coverage.md)
