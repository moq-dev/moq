# [S] Cargo Dependabot bumps land without a hand fix

## Goal

A cargo Dependabot PR whose bump leaves `rs/workspace-hack` or `nix/Cargo.nix` stale lands
through the merge queue without a maintainer touching it, as `.github/dependabot.yml`'s comment
promises: the land fixer regenerates both and re-enqueues it.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

[moq-dev/moq#9901](https://github.com/moq-dev/moq/pull/9901) is the counterexample: the land
fixer didn't regenerate them, and the PR needed a manual fix. Find why from its land-watch
comments and the fixer's run. If the fixer's prompt or permissions live in kixel-ai/quest, fix
them there and bump the flake input; if the repository can make the queue fail with the exact
regeneration command (`cargo hakari generate`, `just rs cargo-nix`), do that here. Either way,
correct the dependabot.yml comment to match what actually happens.
