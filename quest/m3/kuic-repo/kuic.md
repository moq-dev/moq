# [L] kuic and kongest move to moq-dev/kuic

## Goal

`rs/kuic` and `rs/kongest` live in moq-dev/kuic with their history,
published on crates.io with trusted publishers, continuing their own version
lines. moq-tokio, moq-uring, moq-relay, and qmux depend on them by crates.io
version, and the QUIC and congestion quests live in kuic's quest tree.

## Plan

- `git filter-repo` on both paths (and `rs/moq-quic`, kuic's old path).
  They keep their published names and version lines, so no pointer release
  is needed.
- Wait for, or re-target, open PRs that change `rs/kuic` or `rs/kongest`,
  such as the multipath draft
  [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897): ask the
  maintainer before closing any.
- Quests that move, carrying their Plans, when they still change only kuic or
  kongest at move time: the `quic-*` quests in m3 to m5, the
  [multipath](/quest/m3/quic-multipath/README.md) `core`, `routes`, and
  `stripe` children, the [quinn](/quest/m3/vendor-sync/quinn.md) and
  [SCReAM](/quest/m3/vendor-sync/scream.md) vendor syncs, `perf/quic-*`,
  [formal-invariants/quic-and-congestion](/quest/m4/formal-invariants/quic-and-congestion.md),
  and [user-space TCP's engine](/quest/m5/userspace-tcp/engine.md). Quests
  that also change moq-tokio, moq-uring, or moq-relay stay here.
- kuic's sim pair, fuzzers, and benches move with it; moq's tests that drive
  kuic through moq-tokio stay.

Public API: none; the crates publish from another repository. Wire: none.

## Required

- [setup](/quest/m3/kuic-repo/setup.md) - the repository this moves into
