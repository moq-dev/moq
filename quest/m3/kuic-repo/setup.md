# [S] moq-dev/kuic builds, lands, and publishes like moq

## Goal

moq-dev/kuic is a public Cargo workspace that lands through the Kixel Quest
merge queue, builds through the Nix binary caches and the shared mbx cache,
plans its work with its own quest tree, and publishes each crate to crates.io
on landing. It holds no crates yet; the sibling quests move them in.

## Plan

Copy moq-dev/kodecs's setup (its repo quest, finished in
https://github.com/moq-dev/moq/pull/10044): the dev shell pinned to moq's
quest, rust-overlay, and toolchain; release-plz publishing from a `publish`
Environment on main; `quest init`; the merge queue on moq-dev's `public`
runner pool, registered in dotfiles' `ci-runner-list.nix` and
`bin/repo-settings`; and `repo-settings check` clean. This repository's
Dependabot exempts the moved crate names from its cooldown, as it does for
kodecs.

kuic's simulation and fuzz targets join its `just ci`; its real-network
benchmarks follow wherever [swole](https://github.com/kixel-ai/swole) runs
moq's.

## Waiting

- Maintainer (action): create the public repository moq-dev/kuic, then give
  its `publish` Environment `APP_CLIENT_ID` and `APP_PRIVATE_KEY` (a moq-bot
  key) and `CARGO_REGISTRY_TOKEN`, as kodecs has. An agent can run
  `gh repo create moq-dev/kuic --public` once you approve; the secrets are
  yours to add. Verify with `gh api repos/moq-dev/kuic/environments/publish/secrets`.
