# [S] Add a scheduled workflow to open targeted PRs for RustSec-only advisories

## Goal

A scheduled GitHub Actions workflow detects RustSec-only advisories that Dependabot's GHSA feed misses (`cargo audit --json`), applies targeted `cargo update -p ... --precise` bumps (plus `cargo hakari generate` and `just rs cargo-nix`), and opens a PR queued through the normal merge gate.

Non-goals: replacing Dependabot or weakening `deny.toml` checks.

## Plan

Tracked in [moq-dev/moq#10321](https://github.com/moq-dev/moq/issues/10321) (twin of `moq-dev/moq.pro#4751`).

Steps:
- Add a scheduled workflow (preferring a reusable structure if shared with `moq.pro`, or local to `.github/workflows/` first) that runs `cargo audit --json` (or `cargo deny`), identifies patchable advisories not covered by Dependabot, runs `cargo update -p <crate> --precise <patched>` + `cargo hakari generate` + `just rs cargo-nix`, and opens/updates a PR using the repo's PR bot token so the merge queue admits it.
- Keep pull-request/branch workflows read-only and verify with a dry-run test fixture.

Public API: none. Wire: none.

## Related

- [Dependabot hakari regen](/quest/m3/ci/dependabot-hakari-regen.md) - lockfile + hakari + Cargo.nix regeneration for automated Cargo PRs

## Closes

- [#10321](https://github.com/moq-dev/moq/issues/10321)
