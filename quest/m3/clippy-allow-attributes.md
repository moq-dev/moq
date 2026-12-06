# [S] Enable clippy::allow_attributes across the Rust workspace

## Goal

Set `clippy::allow_attributes = "warn"` in root `Cargo.toml` `[workspace.lints.clippy]` and convert or delete every remaining `#[allow(...)]` attribute across `rs/` (outside `kio/macros` UI tests), so stale lint suppressions fail Clippy automatically via `unfulfilled_lint_expectations`.

Non-goals: enabling new restriction lints (`unwrap_used`, `indexing_slicing`, `arithmetic_side_effects`, `panic` stay in [panic-lints-spike](/quest/m3/panic-lints-spike.md)), changing public APIs, or adding new `#[allow]` escape hatches.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10752](https://github.com/moq-dev/moq/issues/10752)): ✅ enable `clippy::allow_attributes = "warn"` workspace-wide and migrate existing `#[allow]` sites to `#[expect(lint, reason = "...")]` or delete dead ones (rejected: leaving it only in `rs/kio/Cargo.toml`).

Guidance:

- `rs/kio/Cargo.toml:108` already enables `allow_attributes = "warn"`, while root `Cargo.toml:78` only enables `allow_attributes_without_reason = "warn"`. CI already compiles Clippy with `-D warnings`.
- Delete suppressions that no longer fire instead of converting them blindly; roughly 165 `#[allow(...)]` sites remain across `rs/` (heaviest in `rs/moq-net`, `rs/kuic`, `rs/kongest`, and `rs/moq-video`, with ~72 `allow(dead_code)`).
- Watch platform-conditional and feature-gated code carefully: a lint that only fires on Linux, macOS, Windows, or wasm32 must use `#[cfg_attr(..., expect(..., reason = "..."))]` (or narrow `#[cfg(...)]` gating) so `unfulfilled_lint_expectations` does not break other targets in cross-lint (`sh/rs/cross-lint.sh`).
- Keep `rs/kio/Cargo.toml` inheriting from `[workspace.lints]` cleanly (drop any redundant crate-local override once root `Cargo.toml` carries it).
- Verify with `just rs lint` and cross-target Clippy checks, and confirm that adding a stale `#[expect]` fails with `unfulfilled_lint_expectations` while a bare `#[allow]` fails with `clippy::allow_attributes`.

Public API: none. Wire: none.

## Closes

- [#10752](https://github.com/moq-dev/moq/issues/10752)

## Related

- [Static agent guardrails](/quest/m3/agent-guardrails.md) - sibling static Clippy guardrails
- [Audit code hygiene](/quest/m3/audit-code.md) - recurring lint and suppression audit
