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

Done (2026-11-30, https://github.com/moq-dev/moq/pull/10004): kodecs lands
through GitHub's merge queue. `queue.yml` calls `queue-build.yml` at main on
`runs-on: [self-hosted, public]`, which runs `nix develop --command just ci`
through the runners' shared mbx store, and `queue-pr.yml` reports
`Merge queue / CI` skipped on pull requests
(https://github.com/moq-dev/kodecs/pull/4,
https://github.com/moq-dev/kodecs/pull/6). The `main` ruleset copies moq's
(required `Merge queue / CI`, squash, one entry), and
https://github.com/moq-dev/kodecs/pull/5, which deleted `.githooks/pre-push`,
landed through it on `nixos-moq-dev-public-1`. Its first merge groups had sat
queued because moq-dev's `public` runner group (id 14) listed no
repositories, so neither moq's queue-build and Nightly nor kodecs could use
it; the group now admits moq-dev/kodecs and its `queue-build.yml` at main
(set through the API).

Remaining:

- Land https://github.com/kixel-ai/dotfiles/pull/451 and let the host deploy
  it. Each `public` slot's mint (`nixos/scripts/ci-runner-token.sh`) resyncs
  group 14's repositories and workflows from `poolWorkflows`, so until it
  deploys, a mint drops kodecs and stalls its queue again. It also lists
  `queue-pr.yml` in `PULL_REQUEST_WORKFLOWS`, clearing kodecs's one
  `repo-settings --org moq-dev check` drift.

This quest stays open on that deploy rather than finishing with this PR: the
queue only stays up once dotfiles' resync keeps kodecs in group 14, and the
crate moves that require this quest would otherwise land into a queue the
next mint stalls. If the check below passes before this PR lands, the
round that lands it deletes this quest instead.

Decided 2026-11-30 (maintainer, /quest-run,
https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ kaapi,
nvenk, and k4l move into kodecs in m2 with their hardware tests (VA-API,
NVENC, V4L2) marked `#[ignore = "requires ..."]`, since no moq-dev GPU runner
exists yet; [GPU CI](/quest/m3/gpu-ci.md) registers its runner for kodecs
later and un-ignores them (rejected: pull GPU CI into m2; hold the three
hardware moves past the 0.22 cut).

crates.io first-publishes each new name by token; trusted publishing can only
be configured once the crate exists, as
[crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) found for
moq. Each crate's move quest adds its trusted publisher after its first
publish.

## Waiting

- kixel-ai/dotfiles: https://github.com/kixel-ai/dotfiles/pull/451 lands and the nixos host deploys it, so a `public` slot's mint keeps moq-dev/kodecs in runner group 14; check `gh api orgs/moq-dev/actions/runner-groups/14/repositories` lists moq-dev/kodecs after the deploy

## Related

- [kodecs](/quest/m2/kodecs/README.md) - the epic this sets up
