# [S] Bump the quest input and re-measure what its hooks cost

## Goal

`flake.lock`'s `quest` input is the latest release, `moq` holds no prose that `quest context` already says, and a blinded comparison shows what the `quest` hooks now do to coding task scores. If they still cost 2 points or more, the maintainer has the numbers to decide whether `moq` keeps its `Quests:` line.

## Plan

Decided 2026-12-21 (maintainer): ✅ measure what shipped (rejected: waiting for check-only hooks, which [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) turned down along with deduplicating `quest skill` output; deleting this quest, which leaves the earlier 4-point drop unchecked). `quest context` did lose its conflict with the repository's subagent rule in [kixel-ai/quest#1410](https://github.com/kixel-ai/quest/pull/1410), the failure blamed for the lost JS sync, so the result may differ now. This supersedes the 2026-12-04 decision to gate the bump on that issue.

Implementation guidance:

- Run `nix flake update quest`, then `quest init` to refresh the `.claude/skills/quest-*` stubs.
- Delete any `moq` prose that `quest context` now repeats.
- Run a 3-replicate blinded comparison, hooks enabled against disabled, on a representative cross-language task that needs a Rust and JS change together. Record the task, the scores and the `quest context` size in the PR.
- If the hooks cost 2 points or more in the median, report it on `kixel-ai/quest` and leave the choice about `Quests:` to the maintainer in the PR's `## Waiting`.

Public API: none. Wire: none.
