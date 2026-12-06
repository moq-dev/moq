# [S] Enable clippy::allow_attributes across the Rust workspace

## Goal

Enable `clippy::allow_attributes = "warn"` across the Rust workspace (root `Cargo.toml` `[workspace.lints.clippy]` plus the crates with crate-local `[lints.*]` tables that do not inherit workspace lints: `rs/moq-net/Cargo.toml`, `rs/bench-harness/Cargo.toml`, and keeping `rs/kio/Cargo.toml`'s existing setting) and convert or delete every remaining `#[allow(...)]` attribute across `rs/` (outside `kio/macros` UI tests), so stale lint suppressions fail Clippy automatically via `unfulfilled_lint_expectations`.

Non-goals: enabling new restriction lints (`unwrap_used`, `indexing_slicing`, `arithmetic_side_effects`, `panic` stay in [panic-lints-spike](/quest/m3/panic-lints-spike.md)), changing public APIs, or adding new `#[allow]` escape hatches.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10752](https://github.com/moq-dev/moq/issues/10752)): ✅ enable `clippy::allow_attributes = "warn"` workspace-wide and migrate existing `#[allow]` sites to `#[expect(lint, reason = "...")]` or delete dead ones (rejected: leaving it only in `rs/kio/Cargo.toml`).

Guidance:

- `rs/kio/Cargo.toml:108` already enables `allow_attributes = "warn"`, while root `Cargo.toml:78` only enables `allow_attributes_without_reason = "warn"`. CI already compiles Clippy with `-D warnings`.
- Because Cargo forbids mixing `[lints] workspace = true` with crate-local `[lints.rust]`, `rs/moq-net/Cargo.toml:256-261` (Verus `check-cfg`), `rs/kio/Cargo.toml:101-108` (Verus `check-cfg`), and `rs/bench-harness/Cargo.toml:23-24` (`cfg(codspeed)`) do not inherit `[workspace.lints]`. Either add `allow_attributes = "warn"` to `rs/moq-net/Cargo.toml` and `rs/bench-harness/Cargo.toml` while keeping `rs/kio/Cargo.toml`'s crate-local table intact, or hoist those `unexpected_cfgs` `check-cfg`s into root `[workspace.lints.rust]` before switching those crates to `[lints] workspace = true`. Do not delete `kio`'s crate-local `allow_attributes = "warn"` without workspace inheritance in place.
- Delete suppressions that no longer fire instead of converting them blindly; roughly 165 `#[allow(...)]` sites remain across `rs/` (heaviest in `rs/moq-net`, `rs/kuic`, `rs/kongest`, and `rs/moq-video`, with ~72 `allow(dead_code)`).
- Watch platform-conditional and feature-gated code carefully: a lint that only fires on Linux, macOS, Windows, or wasm32 must use `#[cfg_attr(..., expect(..., reason = "..."))]` (or narrow `#[cfg(...)]` gating) so `unfulfilled_lint_expectations` does not break other targets in cross-lint (`sh/rs/cross-lint.sh`).
- Verify with `just rs lint` and cross-target Clippy checks, and confirm that adding a bare `#[allow]` in both an inheriting crate and `moq-net` fails with `clippy::allow_attributes`, while a stale `#[expect]` fails with `unfulfilled_lint_expectations`.

Public API: none. Wire: none.

## Closes

- [#10752](https://github.com/moq-dev/moq/issues/10752)

## Related

- [Static agent guardrails](/quest/m3/agent-guardrails.md) - sibling static Clippy guardrails
- [Audit code hygiene](/quest/m3/audit-code.md) - recurring lint and suppression audit
