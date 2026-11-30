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
weekly cargo PR proposes each publish with no person; it lands unattended once
[dependabot-hakari-regen](/quest/m3/ci/dependabot-hakari-regen.md) regenerates
what a cargo bump leaves stale. A change spanning both repositories bumps the
version in its own moq PR.

Decided 2026-11-29 (maintainer, /quest-run): kodecs's `publish` Environment
holds `APP_CLIENT_ID` and `APP_PRIVATE_KEY` (a new moq-bot key; moq-bot is
installed on every moq-dev repository) and `CARGO_REGISTRY_TOKEN`, and
kodecs#3 is merged. Its Release run on main
(https://github.com/moq-dev/kodecs/actions/runs/46335470561) minted the
moq-bot token and entered the dev shell, then failed only because release-plz
finds no packages in the empty workspace. Each landing fails it the same
way until the first crate moves in.

Remaining:

- The merge queue, copied from moq's and rind's: kodecs's `queue.yml`
  (`merge_group`) calling `queue-build.yml` at main on moq-dev's `public`
  runner pool (rind and rust2 have groups of their own; one small workspace
  needs none), `queue-build.yml` running `nix develop --command just ci`, and
  `queue-pr.yml` reporting the context skipped on pull requests. Add
  `kodecs/.github/workflows/queue-build.yml@refs/heads/main` to
  `publicWorkflows.moq-dev` in dotfiles' `nixos/modules/ci-runner-list.nix`
  and `('moq-dev/kodecs', 'queue-pr.yml')` to `PULL_REQUEST_WORKFLOWS` in
  dotfiles' `bin/repo-settings`, turn on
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

## Related

- [kodecs](/quest/m2/kodecs/README.md) - the epic this sets up
