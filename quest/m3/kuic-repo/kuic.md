# [L] kuic and kongest move to moq-dev/kuic

## Goal

`rs/kuic` and `rs/kongest` live in moq-dev/kuic with their history,
published on crates.io with trusted publishers, continuing their own version
lines. moq-tokio, moq-uring, moq-relay, and qmux depend on them by crates.io
version, and the QUIC and congestion quests live in kuic's quest tree.
`moq-crypto`, which kuic depends on, is published on its own version line.

## Plan

- First give `moq-crypto` its own version line (a `version.json` rust
  exemption, like `kio`) and publish it, with its trusted publisher, so kuic
  and qmux can depend on it from crates.io without pinning moq's shared
  minor.
- `git filter-repo` on both paths and their old ones (`rs/moq-quic` for
  kuic, `rs/moq-congestion` for kongest). They keep their published names
  and version lines, so no pointer release is needed.
- Wait for, or re-target, open PRs that change `rs/kuic` or `rs/kongest`,
  such as the multipath draft
  [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897): ask the
  maintainer before closing any.
- Quests that move, carrying their Plans, when they still change only kuic or
  kongest at move time: the `quic-*` quests in m3 to m5, the
  [multipath](/quest/m3/quic-multipath/README.md) `core` and `routes`
  children (`stripe` stays while it requires `paths-linux`), the
  [SCReAM](/quest/m3/vendor-sync/scream.md) vendor sync, kuic's and
  kongest's part of the [quinn](/quest/m3/vendor-sync/quinn.md) vendor sync
  (split off from the `moq-tokio` driver part, which stays and gets its own
  upstream checkpoint in this repository, seeded from the last joint review
  in `rs/kuic/README.md`'s fork ledger), `perf/quic-*`,
  [formal-invariants/quic-and-congestion](/quest/m4/formal-invariants/quic-and-congestion.md),
  and [user-space TCP's engine](/quest/m5/userspace-tcp/engine.md), each
  under the README's rules for `Required` links.
- kuic's sim pair, fuzzers, and benches move with it; moq's tests that drive
  kuic through moq-tokio stay.

Public API: none; the crates publish from another repository. Wire: none.

## Required

- [setup](/quest/m3/kuic-repo/setup.md) - the repository this moves into
