# [S] Slim AGENTS.md using quest context packs and .claude/rules

## Goal

Root `AGENTS.md` (currently 4.2 KB / 42 lines) shrinks to ~15-20 lines of true repo-wide MoQ invariants by dropping rules promoted to `quest context` (`rust`, `ts`, `nix`, `pr`) or already in `CONTRIBUTING.md`, moving `# Cross-Package Sync` into a path-scoped `.claude/rules/cross-package-sync.md` (with `.agents/rules -> ../.claude/rules`), and keeping no unhooked `API.md`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`):

- ✅ Do not create a standalone unhooked `API.md`: agents touch public APIs during ordinary edits without a reliable trigger, so missing it costs a review/rework round (rejected: moving `# Public API` into `API.md`).
- ✅ Use standard `.claude/rules/*.md` with `paths:` YAML frontmatter (symlinked as `.agents/rules -> ../.claude/rules`, matching `.agents/skills -> ../.claude/skills`), which Claude Code loads natively and `quest hook` bridges to Codex (rejected: Quest-specific rule format; keeping `# Cross-Package Sync` in root `AGENTS.md`).

Planned edits once `kixel-ai/quest`'s `context-packs` release lands and `moq` bumps its `quest` flake input:

- Bump `flake.lock`'s `quest` input if not already on the release containing `context-packs`.
- Delete from root `AGENTS.md` what is now covered by `quest context` (`rust`/`ts`/`nix`/`pr`) or `CONTRIBUTING.md`:
  - "Never match on errors; it's brittle." (in `quest context rust`)
  - "Model lifecycles as one enum/union..." (in `quest context rust`/`ts`; keep MoQ-specific concrete examples in `REVIEW.md` if still valuable)
  - Generic API rules: nesting fields by role, prefer module over one-off package, no sentinel values (keep MoQ's leading `.` path exception), enforce policy at creation / no `allow-*` flags (in `quest context rust`/`CONTEXT.md`)
  - Breaking PR migration note in Impact, `PRs target main` / `release` note, and `target/` scratch / `just check` scope (already in `CONTRIBUTING.md` and `quest context pr`).
- Move `# Cross-Package Sync` (`moq-ffi`, Rust/JS mirror pairs, draft updates, `just test interop --all`) to `.claude/rules/cross-package-sync.md` with `paths:` covering `rs/moq-net/**`, `rs/moq-ffi/**`, `rs/moq-auth/**`, `rs/hang/**`, `js/net/**`, `js/hang/**`, `js/auth/**`, `drafts/**`, and add `.agents/rules -> ../.claude/rules`.
- Keep repo-wide MoQ invariants in root `AGENTS.md`: identity immutability, cache transparency, state via MoQ not polling, `moq-lite` over IETF, bufferbloat impairment, no protocol-version branching outside `moq-net`, leading `.` hidden path exception, media-platform scope boundary, and wire rollout compatibility.
- Verify `just check` and `quest check` pass and measure before/after byte counts in `## Validation`.

## Waiting

- kixel-ai/quest: `quest/m0/context-packs` epic landed and released (expanded built-in `rust`/`ts`/`nix` packs, `Read` triggers, and Codex `.claude/rules/` bridge); check `https://github.com/kixel-ai/quest/tree/main/quest/m0/context-packs`

## Related

- [Audit agent instructions](/quest/m3/audit-instructions.md) - broader recurring instructions audit gated on the `0.22.0` release cut
