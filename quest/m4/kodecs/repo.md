# [S] moq-dev/kodecs builds, lands, and publishes like moq

## Goal

moq-dev/kodecs is a public Cargo workspace that lands through the Kixel Quest
merge queue, builds through the Nix binary caches and the shared mbx cache,
plans its work with its own quest tree, and publishes each crate to crates.io
on landing. It holds no crates yet; the sibling quests move them in.

## Plan

Agent decisions (2026-11-29, /quest-plan):

- Transfer kixelated/k264 to moq-dev and rename it `kodecs`, rather than
  creating a fresh repository, so the maintainer's decision to move k264
  into it is literally a move and its license files carry over. Make it public
  when the first crate publishes.
- Copy moq's setup instead of inventing one: the dev shell and flake layout,
  `just ci`, release-plz publishing from a protected `publish` environment,
  `quest init` with the pinned quest, and `repo-settings check` from dotfiles'
  `bin/repo-settings` for the org rulesets. Until its merge queue is live,
  commit a `.githooks/pre-push` running `just ci`.
- Hardware tests (VA-API, NVENC, V4L2) run in kodecs's merge queue on the
  GPU hosts moq's queue uses ([GPU CI](/quest/m3/gpu-ci.md)), so moving kaapi,
  nvenk, and k4l doesn't turn their tests into skips. Those runners are
  registered for moq-dev/moq only: register them for moq-dev/kodecs too, and
  before each crate moves, show a kodecs queue run executing (not skipping)
  its hardware tests: VA-API on an Intel or AMD render node, NVENC on the
  NVIDIA host, and V4L2 against a `vivid` device.
- Set up an automated PR in moq-dev/moq that bumps kodecs crates after each
  publish (dependabot, which moq already runs, or release-plz's own PR), so
  the cross-repository round trip needs no person.

crates.io first-publishes each new name by token; trusted publishing can only
be configured once the crate exists, as
[crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) found for
moq. Each crate's move quest adds its trusted publisher after its first
publish.

## Related

- [kodecs](/quest/m4/kodecs/README.md) - the epic this sets up
