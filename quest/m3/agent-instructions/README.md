# Agent instructions slimming and executable lints

## Goal

Replace unstructured agent-facing prose and recurring ablation failure modes in `moq` with executable lints, path-scoped context (`CLAUDE.md` `@AGENTS.md`, scoped `verify-*` skills, `.ignore`), and a lean domain-only `AGENTS.md` hierarchy (superseding `slim-agent-instructions.md`), while coordinating upstream `kixel-ai/quest` context slimming via [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390).

Non-goals: writing quests or PRs inside `kixel-ai/quest`, deleting user-facing `doc/` site pages or active 0.22 release-cut ledgers (`BREAKING.md`, `migrate-0.22/`), or weakening any existing CI gate.

## Plan

Supersedes the 2026-11-29 `slim-agent-instructions.md` plan after a 2026-12-04 blinded 3-condition x 3-replicate ablation (`moq_auth::Scope::max_lifetime` task, `codex` / `gpt-6.1-sol` workers, 10-pt automated Rust+JS probes + 10-pt blinded `Claude Opus 5.5` judge):

- Condition A (full `moq` instructions + `quest` hooks/stubs, ~108.6 KB): median **15.5/20** (0/3 JS sync).
- Condition B (pruned domain-only instructions, 0 `quest`, ~11.8 KB): median **19.5/20** (2/3 JS sync).
- Condition C (minimal 269 B root `AGENTS.md` only): median **14.5/20** (0/3 JS sync; 1/3 broke creation-only verification).

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Keep root `AGENTS.md`'s `Quests: ` line and `.claude/skills/quest-*` stubs in `moq` for now so `quest hook` guardrails and `/quest-*` workflows keep working, and gate `moq`'s `quest` flake bump and re-evaluation on [kixel-ai/quest#1390](https://github.com/kixel-ai/quest/issues/1390) (rejected: dropping `Quests:` and `quest-*` stubs immediately; keeping stubs while dropping `Quests:`).
- ✅ Land this plan as a clean plan-only `quest-plan/` PR off `origin/main` covering the full epic; the already-verified Condition B + lint commits on `chore/agent-instructions-audit` stay ready as the implementation base for the first quest after restoring `Quests:` and `.claude/skills/quest-*` (rejected: planning only remaining follow-ups).
- ✅ Plan all three additional mechanical lints from the audit and ablation failure modes: `kio` host wall-clock deny in unit tests, Cargo `{ workspace = true }` lint + cleanup, and broader Rust/JS wire-field parity (`moq-auth` `Claims`/`Grant` and `hang` catalog) (rejected: dropping workspace-dep lint or broader wire parity).
- ✅ Include all three May 2026 Claude Code large-codebase ergonomics improvements in one `[S]` quest: 1-line `CLAUDE.md` (`@AGENTS.md`), path-scoped `verify-*` skills, and `.ignore` for generated/audit blobs (rejected: skipping `CLAUDE.md` or `.ignore`).

## Related

- [Audit agent instructions](/quest/m3/audit-instructions.md) - recurring post-cut instructions audit
