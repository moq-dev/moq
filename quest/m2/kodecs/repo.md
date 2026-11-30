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

- Let the host deploy https://github.com/kixel-ai/dotfiles/pull/451
  (merged 2026-11-30). Each `public` slot's mint
  (`nixos/scripts/ci-runner-token.sh`) does not resync group 14: it checks
  that the group's workflows and repositories equal the deployed
  `poolWorkflows` exactly and refuses to register otherwise. Until the deploy,
  a restarted `public` slot fails that check, since the group now admits
  kodecs and its workflow, and registers no runner for moq or kodecs. A group
  that only looks right (kodecs listed, as set by hand) proves nothing about
  the deployed policy. dotfiles#451 also lists `queue-pr.yml` in
  `PULL_REQUEST_WORKFLOWS`, clearing kodecs's one
  `repo-settings --org moq-dev check` drift.

This quest stays open on that deploy rather than finishing with this PR: the
queue only stays up once a `public` slot registers under the deployed policy
with kodecs in it, and the crate moves that require this quest would
otherwise land into a queue the next slot restart stalls. If the check below
passes before this PR lands, the round that lands it deletes this quest
instead.

Decided 2026-11-30 (maintainer, /quest-run,
https://github.com/moq-dev/moq/pull/10004#issuecomment-7270073808): ✅ kaapi,
nvenk, and k4l move into kodecs in m2 with their hardware tests (VA-API,
NVENC, V4L2) marked `#[ignore = "requires ..."]`, since no moq-dev GPU runner
exists yet; [GPU CI](/quest/m3/gpu-ci.md) registers its runner for kodecs
later and un-ignores them (rejected: pull GPU CI into m2; hold the three
hardware moves past the 0.22 cut). k4l's V4L2 tests need only the kernel's `vivid`
camera, not a GPU, so GPU CI leaves them ignored and
[k4l](/quest/m2/kodecs/k4l.md) carries their hosted Nightly run into kodecs; kaapi's VA-API tests need an Intel or AMD render
node, which GPU CI's NVIDIA runner does not provide.

crates.io first-publishes each new name by token; trusted publishing can only
be configured once the crate exists, as
[crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) found for
moq. Each crate's move quest adds its trusted publisher after its first
publish.

## Waiting

- kixel-ai/dotfiles: the nixos host deploys https://github.com/kixel-ai/dotfiles/pull/451 (merged 2026-11-30), so a `public` slot's mint accepts runner group 14 with moq-dev/kodecs in it; check, after the deploy, that a `container@nixos-moq-dev-public-*` restart registered its runner with no `Runner group public ...` refusal in its journal (`gh api orgs/moq-dev/actions/runner-groups/14/runners` lists it online), and that a kodecs `merge_group` run created after that registration succeeded (`gh api repos/moq-dev/kodecs/actions/runs?event=merge_group`). Group 14 listing moq-dev/kodecs alone does not count: it was set by hand.

## Related

- [kodecs](/quest/m2/kodecs/README.md) - the epic this sets up
