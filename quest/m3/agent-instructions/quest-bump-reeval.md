# [S] Bump slimmed quest input and re-run blinded ablation on quest context

## Goal

Bump `flake.lock`'s `quest` input once [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) ships decoupled hooks and slimmed `quest context`/skills, drop any remaining duplicated prose in `moq`, and verify via a quick blinded A/B check that `quest` hooks no longer regress coding task scores.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Gate `moq`'s `quest` flake bump and hook/stub cleanup on upstream [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) rather than detaching `moq` from `quest` immediately (rejected: dropping `Quests:` and `.claude/skills/quest-*` before upstream decouples PreToolUse checks from `quest context` injection).

Implementation guidance:

- Run `nix flake update quest` and `quest init` (or update `.claude/skills/quest-*` stubs) once the upstream fix lands.
- Confirm `quest hook` enforces deterministic PreToolUse checks without injecting redundant or conflicting `quest context` prose on normal coding tasks.
- Re-run a 3-replicate blinded comparison (`quest` hooks enabled vs disabled) on a representative cross-language task; if `quest` hooks still degrade median score by >= 2 points, keep `quest` hooks check-only and report the residual gap upstream.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) lands and releases decoupled check-only hooks, slimmed `quest context` without the subagent/repo-invariant conflict, and deduplicated `quest skill` outputs (verify via `quest context` byte size and `quest hook --help` after `nix flake update quest`)

## Required

- [Prune dead agent prose and add executable arch, unsafe, sideEffects, and auth Scope parity lints](/quest/m3/agent-instructions/prune-and-arch-lints.md) - baseline domain-only `AGENTS.md` and lints
