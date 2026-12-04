# [S] Claude Code large-codebase ergonomics: CLAUDE.md, path-scoped verify skills, and .ignore

## Goal

Ensure Claude Code natively loads root `AGENTS.md`, stop `.claude/skills/verify-*` descriptions from burning system-prompt space outside their covered crates (`rs/moq-net`, `rs/kuic`, `rs/moq-tokio`), and exclude large generated and historical audit blobs from default agent search via `.ignore`.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):

- ✅ Ship all three items together in one PR: 1-line `CLAUDE.md` (`@AGENTS.md`), path-scoped `verify-*` skills, and `.ignore` (not hard `permissions.deny`) for generated/audit blobs (rejected: skipping `CLAUDE.md` or `.ignore`; using hard `permissions.deny` which blocks legitimate edits to `nix/Cargo.nix` or `migrate-0.22/`).

Implementation guidance:

- Add root `CLAUDE.md` containing only `@AGENTS.md` so Claude Code auto-loads the pruned root domain invariants without duplicating them (matching `quest context prompting` and Anthropic's May 2026 large-codebase guidance).
- Scope each `.claude/skills/verify-*/SKILL.md` (currently 35.9 KB total, 0/9 opened during normal coding, ~1.2 KB always-on prompt catalog cost) by deriving its trigger paths directly from its `## Coverage` rows (including `rs/moq-tokio/src/connection.rs` for `verify-reconnect`, `rs/kuic/**` for `verify-credit`, and the corresponding `rs/moq-net/**` paths), using Claude Code's `paths:` frontmatter (or `.claude/rules/` bridged by `quest hook` for Codex, symlinked via `.agents/rules -> ../.claude/rules`). Extend `sh/coverage-tables.py` to check that every Coverage-table source path is matched by the skill's declared path scope so future coverage additions cannot silently miss the trigger, and keep `sh/dispatch.sh`'s `coverage_tables` module passing (including any `.claude/rules/` scope files in its selector if rules hold the trigger paths).
- Add a root `.ignore` file excluding noisy generated/audit blobs from default `rg`/agent search (`nix/Cargo.nix`, `.github/*-audit.json`, `.github/relay-cpu-bisect.json`, `.github/release-perf.json`, `migrate-0.22/`) while leaving them directly readable and editable by path. Verify `just check` and `sh/dispatch.sh` are unaffected.

Public API: none. Wire: none.

## Required

- [Prune dead agent prose and add executable arch, unsafe, sideEffects, and auth Scope parity lints](/quest/m3/agent-instructions/prune-and-arch-lints.md) - slimmed root `AGENTS.md` in place before wiring `CLAUDE.md`
