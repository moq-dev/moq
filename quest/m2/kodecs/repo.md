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

Done (2026-11-30, https://github.com/moq-dev/moq/pull/10004): the merge
queue's workflows are on kodecs's main
(https://github.com/moq-dev/kodecs/pull/4 and
https://github.com/moq-dev/kodecs/pull/6): `queue.yml` calls
`queue-build.yml` at main on `runs-on: [self-hosted, public]`, which runs
`nix develop --command just ci` through the runners' shared mbx store, and
`queue-pr.yml` reports `Merge queue / CI` skipped on pull requests. moq-dev's
`public` runner group admits moq-dev/kodecs and
`kodecs/.github/workflows/queue-build.yml@refs/heads/main` (set through the
API; https://github.com/kixel-ai/dotfiles/pull/451 makes each slot's mint keep
it and lists `queue-pr.yml` in `PULL_REQUEST_WORKFLOWS`). kodecs has a `main`
ruleset copied from moq's (required `Merge queue / CI`, squash merge queue,
one entry), left `disabled` for now.

Remaining:

- Make the `public` pool take kodecs's merge-group job. Three merge groups for
  https://github.com/moq-dev/kodecs/pull/5 sat queued for 26, 6, and 7
  minutes with both `nixos-moq-dev-public-*` runners online, idle, in group
  14, with broker sessions created, under both `runs-on: {group: public,
  labels: public}` and `[self-hosted, public]`, and even while the group's
  workflow restriction was briefly lifted. No job has ever run on either
  org's `public` pool, so this is the pool's first job: find why GitHub never
  assigns it (moq-dev/moq's own queue still runs on `moq-queue`, whose
  registration is the same apart from the group).
- Then set the `main` ruleset's enforcement back to `active`, land
  https://github.com/moq-dev/kodecs/pull/5 (deletes `.githooks/pre-push`)
  through the queue, land https://github.com/kixel-ai/dotfiles/pull/451, and
  confirm `repo-settings --org moq-dev check` reports no kodecs drift.
- Hardware tests (VA-API, NVENC, V4L2) in kodecs's merge queue: no moq-dev
  GPU runner exists yet. [GPU CI](/quest/m3/gpu-ci.md) plans the NVIDIA one
  for moq-dev/moq; the only GPU runner today is kixel-ai/kixel.ai's
  nightly runner. See Waiting.

crates.io first-publishes each new name by token; trusted publishing can only
be configured once the crate exists, as
[crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) found for
moq. Each crate's move quest adds its trusted publisher after its first
publish.

## Waiting

- Maintainer: No moq-dev GPU runner exists ([GPU CI](/quest/m3/gpu-ci.md), m3, plans the first), so kodecs's queue cannot run kaapi's, nvenk's, or k4l's hardware tests when they move in m2. How should the moves handle them?
  - Move with the hardware tests `#[ignore = "requires ..."]`, gated later by GPU CI (Recommended) - keeps the 0.22 moves on schedule; GPU CI's runner then registers for kodecs too, and its Plan lists kodecs's tests; this quest drops the hardware bullet
  - Pull GPU CI into m2 ahead of the hardware moves - the tests gate from the first move, but the NVIDIA runner container, plus VA-API and vivid hosts, block the 0.22 cut
  - Keep the hardware moves until GPU CI lands - moves kaapi, nvenk, and k4l past the 0.22 cut, reversing the decision that the cut publishes final names

## Related

- [kodecs](/quest/m2/kodecs/README.md) - the epic this sets up
