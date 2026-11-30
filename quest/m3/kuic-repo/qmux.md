# [M] qmux moves to moq-dev/kuic

## Goal

`rs/qmux` lives in moq-dev/kuic with its history, published on crates.io
with a trusted publisher on its own version line. moq-tokio and moq-relay
depend on it by crates.io version, and the QMux quests live in kuic's quest
tree.

## Plan

- `git filter-repo --path rs/qmux`; it keeps its name and version line.
  `@moq/qmux` stays in this repository.
- Quests that change only qmux move, under the README's rules for
  `Required` links: [qmux-consolidation/core](/quest/m4/qmux-consolidation/core.md)
  stays while `handles` and `verify` here require it. Those that also change
  moq-tokio, moq-relay, or `js/qmux` stay here.

Public API: none; the crate publishes from another repository. Wire: none.

## Required

- [qmux-api](/quest/m3/kuic-repo/qmux-api.md) - qmux must not depend on moq-net
- [kuic and kongest](/quest/m3/kuic-repo/kuic.md) - qmux depends on kuic
