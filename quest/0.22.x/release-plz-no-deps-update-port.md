# [XS] Port release-plz no-dependency-updates config to release

## Goal

`release`'s `.release-plz.toml` sets `dependencies_update = false`, matching `main`, so release-plz PRs for the next release bump only workspace crates instead of pulling third-party `Cargo.lock` upgrades. release-plz reads this config only on `release`, so `main`'s change has no effect until this lands.

## Plan

The backport [moq-dev/moq#11506](https://github.com/moq-dev/moq/pull/11506) carries the one-file change from [moq-dev/moq#11505](https://github.com/moq-dev/moq/pull/11505). Once it merges, release-plz regenerates its open patch PR ([moq-dev/moq#11487](https://github.com/moq-dev/moq/pull/11487)) without the third-party upgrades; delete this quest in a deletion-only PR into `main`.

## Waiting

- moq-dev/moq: [moq-dev/moq#11506](https://github.com/moq-dev/moq/pull/11506) merges into `release`; check with `gh pr view 11506 --json state`

## Closes

- [#11141](https://github.com/moq-dev/moq/issues/11141)
