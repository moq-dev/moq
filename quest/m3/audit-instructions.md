# [XL] Audit agent instructions

## Goal

Every file agents load from this repository (`AGENTS.md`/`CLAUDE.md` at all depths, `CONTRIBUTING.md`, `REVIEW.md`, skills and their descriptions, path-scoped rules, hook context, and code-injected prompts) is concise, consistent, aligned with current harness and model guidance, and effective. Gather models and harnesses from PR `## Models` and review records, current official Claude Code, Codex, and Agent Skills guidance, and evidence (review findings and `## Caused by` via `quest usage --since`, PR bodies, and review records, plus this repository's user corrections via `quest messages --since`, counted and paraphrased, never quoted). Look for harness load-budget overruns, files a harness fails to load, contradictions, duplicates, broken commands, flags, paths, or links, rules ignored or unused in evidence, gaps against current guidance, prose that architecture, types, tests, or lints could enforce instead (replace and delete it), and `RISK.md` rating instruction files below medium. Report machine-level or upstream-shipped files (such as `quest`'s) as issues on their owners; don't turn new mistakes into rules or change model selection here. Cut, consolidate, and rewrite in this PR (`/quest-review` and the pick prompt serve as user agreement for routine trims), leaving consequential choices under `## Waiting`. Record the cutoff date and commit, hosts read, measured sizes per harness, guidance read dates, and kept-rule justifications in the next run's Plan. Run per [Recurring audits](/quest/README.md).

## Role

- advice

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts

## Related

- [Agent instructions slimming and executable lints](/quest/m3/agent-instructions/README.md) - 2026-12-04 ablation-backed instruction pruning and lint epic
