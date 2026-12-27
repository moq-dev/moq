# [S] Design cross-language Connection diagnostics in 0.23

## Goal

In `0.23`, design and ship connection fault/reconnect diagnostics (replacing reverted JS-only `#14497`) symmetrically across Rust (`moq-net`/`moq-tokio`) and TypeScript (`@moq/net`) with a coherent public shape that preserves default developer-facing failure visibility (`console.warn`/`console.error` / `tracing::warn!`), aligns timestamps with `@moq/clock` `Instant` (matching `Connection.Sample.at`), records each failure once, and retains post-mortem diagnostics when a connection is disabled.

Non-goals: silencing default terminal failure warnings into a pull-only ring buffer, exposing internal implementation-coupled 12-string unions, or changing wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14497` in `0/` (`/quest/0/revert-js-unreleased-apis.md`) and design a clean, mirrored Rust + JS diagnostics API in `0.23`.

Design constraints learned from `#14497`:

- **Mirror Rust and JS (`AGENTS.md` Cross-Package Sync)**: define one nested diagnostics shape across `moq-tokio`/`moq-net` and `@moq/net` (avoid splitting `connection.reconnects` at top level from a single-method `connection.diagnostics.snapshot()` wrapper).
- **Preserve default DX**: keep `console.warn`/`console.error` (with redacted URLs) on terminal failures, GOAWAY refusals, and auth endings rather than dropping real error messages into `"connection attempt failed"` inside a silent ring buffer.
- **Correctness**: record each protocol failure once (not in both `closeViolation` and `#fail`), keep `at: Instant` consistent with `Sample.at`, describe `credit_stall` accurately as a timeout/suspected stall, and do not wipe diagnostics on `enabled.set(false)` so callers can inspect why a disabled connection failed.

Validation:

- Run `just rs fast moq-net`, `just rs fast moq-tokio`, `just js fast net`, `just test interop --all`, and `quest gate just ci`.

Public API: `0.23` Rust (`moq-net`/`moq-tokio`) and JS (`@moq/net`) connection diagnostics API. Wire: none.

## Related

- [Revert unreleased JS SDK APIs](/quest/0/revert-js-unreleased-apis.md) - reverts `#14497` before `0.22` release
