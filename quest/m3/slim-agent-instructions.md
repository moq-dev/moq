# [S] Slim AGENTS.md using quest context packs and .claude/rules

## Goal

Root `AGENTS.md` (currently 4.2 KB / 42 lines) shrinks to ~15-20 lines of true repo-wide MoQ invariants by dropping rules promoted to `quest context` (`rust`, `ts`, `nix`, `pr`) or moved to `CONTRIBUTING.md`, moving `# Cross-Package Sync` into a path-scoped `.claude/rules/cross-package-sync.md` (with `.agents/rules -> ../.claude/rules`), updating internal pointers to the moved sections, and keeping no unhooked `API.md`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`):

- ✅ Do not create a standalone unhooked `API.md`: agents touch public APIs during ordinary edits without a reliable trigger, so missing `API.md` risks expensive review/rework rounds (rejected: moving `# Public API` into `API.md`).
- ✅ Use standard `.claude/rules/*.md` with `paths:` YAML frontmatter (symlinked as `.agents/rules -> ../.claude/rules`, matching `.agents/skills -> ../.claude/skills`), which Claude Code loads natively and `quest hook` bridges to Codex (rejected: Quest-specific rule format; keeping `# Cross-Package Sync` in root `AGENTS.md`).

Planned edits once `kixel-ai/quest`'s `context-packs` release lands and `moq` bumps its `quest` flake input:

- Bump `flake.lock`'s `quest` input if not already on the release containing `context-packs`.
- Delete from root `AGENTS.md` only what is confirmed covered by the released `quest context` packs or `CONTRIBUTING.md`:
  - "Never match on errors; it's brittle." (delete only after confirming both `rust` and `ts` packs carry it; otherwise keep in root `AGENTS.md`).
  - "Model lifecycles as one enum/union..." (covered by `quest context rust` and `ts`; keep MoQ-specific concrete examples in `REVIEW.md`).
  - Generic API rules: nesting fields by role, prefer module over one-off package, no sentinel values (keep MoQ's leading `.` path exception), enforce policy at creation / no `allow-*` flags (covered by `quest context rust` / `CONTEXT.md`). Preserve the MoQ-specific clause "mirror API names across Rust, JS, and bindings" in `.claude/rules/cross-package-sync.md` (or root `AGENTS.md`).
  - Breaking PR migration note in Impact and `PRs target main` / `release` note (already in `CONTRIBUTING.md` and `quest context pr`).
- Move (do not delete) the `target/` scratch and `just check`/`just fix` scope line (`AGENTS.md:33`) into `CONTRIBUTING.md` (currently absent from `CONTRIBUTING.md`), so external Nix build-output warnings stay documented.
- Move `# Cross-Package Sync` (`moq-ffi`, Rust/JS mirror pairs, "mirror API names across Rust, JS, and bindings", draft updates, `just test interop --all`) to `.claude/rules/cross-package-sync.md` with `paths:` covering:
  - Rust/JS wire and protocol pairs plus drafts: `rs/moq-net/**`, `rs/moq-auth/**`, `rs/moq-e2ee/**`, `rs/moq-json/**`, `rs/moq-loc/**`, `rs/moq-msf/**`, `rs/moq-stats/**`, `rs/hang/**`, `rs/qmux/**`, `js/net/**`, `js/auth/**`, `js/e2ee/**`, `js/json/**`, `js/loc/**`, `js/msf/**`, `js/stats/**`, `js/hang/**`, `js/qmux/**`, `drafts/**`.
  - Gateways: `rs/moq-cli/**`, `rs/moq-hls/**`, `rs/moq-rtmp/**`, `rs/moq-rtsp/**`, `rs/moq-srt/**`, `rs/moq-webrtc/**`, `rs/moq-gst/**`.
  - Binding cores and wrappers: `rs/moq-ffi/**`, `rs/libmoq/**`, `py/**`, `go/**`, `kt/**`, `swift/**`, `dart/**`, `c/**`, `cpp/**`.
  - Add the `.agents/rules -> ../.claude/rules` symlink.
- Update internal references that cite the old sections: `.opencode/agent/review.md` (lines 56, 61, 66), `README.md` (line 150), and `doc/setup/agent.md` (lines 42-58), pointing them at `.claude/rules/cross-package-sync.md` (and noting `.claude/rules/` in `doc/setup/agent.md` for harnesses such as OpenCode, Cursor, and Copilot that do not auto-load `.claude/rules`). Add a one-line cross-package sync check to `REVIEW.md` so `quest review` (which loads base `AGENTS.md`/`CLAUDE.md`/`REVIEW.md`) keeps enforcing Rust/JS/FFI/draft parity after `# Cross-Package Sync` moves out of `AGENTS.md`.
- Explicitly keep in root `AGENTS.md`:
  - `# Context` pointer to `doc/setup/repository.md` (and trusting this checkout's source over published API references).
  - Repo-wide MoQ invariants: identity immutability, cache transparency, state via MoQ not polling, `moq-lite` over IETF, bufferbloat impairment plus "Anything that fans out gets a benchmark swept over both axes", no protocol-version branching outside `moq-net`, leading `.` hidden path exception, media-platform scope boundary, and wire rollout compatibility.
  - The `Quests: before any work, run quest context` bootstrap line and the `quest` binary flake-input line.
- Verify `just ci` and `quest check` pass and measure before/after byte counts in `## Validation`.

## Waiting

- kixel-ai/quest: `main` lands the `context-packs` epic (planned in https://github.com/kixel-ai/quest/pull/1043), verified positively once `nix flake update quest` brings in `quest context --list` showing `nix`, `Read` triggers, and `quest hook` bridging `.claude/rules/*.md` for Codex

## Related

- [Audit agent instructions](/quest/m3/audit-instructions.md) - broader recurring instructions audit gated on the `0.22.0` release cut
