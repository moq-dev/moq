# [S] moq-dev/kodecs builds, lands, and publishes like moq

## Goal

moq-dev/kodecs is a public Cargo workspace that lands through the Kixel Quest
merge queue, builds through the Nix binary caches and the shared mbx cache,
plans its work with its own quest tree, and publishes each crate to crates.io
on landing. It holds no crates yet; the sibling quests move them in.

## Plan

Done (2026-11-29, https://github.com/moq-dev/moq/pull/9994): kixelated/k264
was transferred to moq-dev and renamed `kodecs`, and made public. Its
setup PR, https://github.com/moq-dev/kodecs/pull/3, adds the empty workspace,
a dev shell pinned to moq's quest, rust-overlay, and toolchain (so
`nix.moq.dev` and mbx serve both), `just ci` in a `.githooks/pre-push`,
release-plz publishing from the `publish` Environment (main only), and
`quest init`. Dotfiles' `repo-settings` is applied to it. This repository's
Dependabot exempts the kodecs crate names from its 7-day cooldown, so its
weekly cargo PR picks up each publish with no person; a change spanning both
repositories bumps the version in its own moq PR.

Remaining, once kodecs#3 lands:

- The merge queue, copied from moq's and rind's: kodecs's `queue.yml`
  (`merge_group`) calling `queue-build.yml` at main on moq-dev's `public`
  runner pool (rind and rust2 have groups of their own; one small workspace
  needs none), `queue-build.yml` running `nix develop --command just ci`, and
  `queue-pr.yml` reporting the context skipped on pull requests. Add
  `kodecs/.github/workflows/queue-build.yml@refs/heads/main` to
  `publicWorkflows.moq-dev` in dotfiles' `nixos/modules/ci-runner-list.nix`
  and to `PULL_REQUEST_WORKFLOWS` in dotfiles' `bin/repo-settings`, turn on
  GitHub's merge queue for `main` requiring `Merge queue / CI`, delete
  `.githooks/pre-push`, and land a PR through the queue to show it works
  (`repo-settings check` then reports no kodecs drift).
- Hardware tests (VA-API, NVENC, V4L2) run in kodecs's merge queue on the
  GPU hosts moq's queue uses ([GPU CI](/quest/m3/gpu-ci.md)), so moving kaapi,
  nvenk, and k4l doesn't turn their tests into skips. Those runners are
  registered for moq-dev/moq only: register them for moq-dev/kodecs too, and
  before each crate moves, show a kodecs queue run executing (not skipping)
  its hardware tests: VA-API on an Intel or AMD render node, NVENC on the
  NVIDIA host, and V4L2 against a `vivid` device. Each hardware crate's move
  quest does this for its own tests.

crates.io first-publishes each new name by token; trusted publishing can only
be configured once the crate exists, as
[crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) found for
moq. Each crate's move quest adds its trusted publisher after its first
publish.

## Waiting

- Maintainer (action): add `APP_CLIENT_ID`, `APP_PRIVATE_KEY` (the moq-bot GitHub App, installed with access to moq-dev/kodecs), and `CARGO_REGISTRY_TOKEN` (a crates.io token that may publish new crates) as secrets of moq-dev/kodecs's `publish` Environment, which kodecs's release workflow reads on each landing. An agent cannot: the moq-bot key is in no store it reads, and its GitHub token lacks `admin:org` to change the App's repository access; Bitwarden's `cargo-ci-credential` may be the crates.io token. Done when `gh api repos/moq-dev/kodecs/environments/publish/secrets -q '.secrets[].name'` lists all three.

## Related

- [kodecs](/quest/m2/kodecs/README.md) - the epic this sets up
