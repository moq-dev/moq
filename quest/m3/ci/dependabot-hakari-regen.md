# [S] Cargo Dependabot bumps land without a hand fix

## Goal

A cargo Dependabot PR whose bump leaves `rs/workspace-hack` or `nix/Cargo.nix` stale lands
through the merge queue without a maintainer touching it, as `.github/dependabot.yml`'s comment
promises: the land fixer regenerates both and re-enqueues it.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Diagnosed 2026-12-07 from [moq-dev/moq#9901](https://github.com/moq-dev/moq/pull/9901)'s
land-watch notes: the fixer did run `cargo hakari generate` and `just rs cargo-nix`, but quest's
land fixer treats `nix/` as a protected build path (`BUILD` in kixel-ai/quest
`packages/cli/src/land-fixer.ts`), so it can never push a regenerated `nix/Cargo.nix` and hands
every lock-changing cargo bump back. (#9901 also broke on mdns-sd 0.22's API, a real handback.)
The queue now names both regeneration commands, and `.github/dependabot.yml` and
`CONTRIBUTING.md` describe the handback. What remains is letting the fixer push the plan, per
the maintainer's pick in [moq-dev/moq#11052](https://github.com/moq-dev/moq/pull/11052):
move the generated plan out of `nix/` (the queue's `just rs cargo-nix --check` already rejects
any content that isn't the generator's output), or teach quest a per-repository exemption for
generated files under protected paths.
