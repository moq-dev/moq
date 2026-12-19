# [S] Add Drained::forced_links to distinguish forced cluster links from clients

## Goal

Add additive `pub forced_links: usize` alongside `pub forced: usize` on `#[non_exhaustive]` `moq_relay::shutdown::Drained` so embedders can distinguish force-closed client sessions from force-closed dialed/accepted cluster peer links, verified with link-only and client-ignoring-GOAWAY drain tests.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12472](https://github.com/moq-dev/moq/issues/12472)):

- ✅ Add additive `pub forced_links: usize` alongside `pub forced: usize` now in `0.22.x` (rejected: deferring a breaking nested `Forced { clients, links }` struct to `0.23`; leaving clients and cluster links combined).

Context: `moq_relay::shutdown::Drained` (`rs/moq-relay/src/shutdown.rs:138`) is `#[non_exhaustive]` and currently reports only `pub forced: usize`, combining force-closed client sessions with dialed and accepted cluster links. Because cluster peers routinely hold links open until the drain deadline, embedder alerts on `forced > 0` fire even when no client was cut.

Steps:

- Add `pub forced_links: usize` to `moq_relay::shutdown::Drained` counting the cluster links (dialed or accepted) within `forced`, so forced clients equal `forced - forced_links` and existing `forced` semantics stay backwards-compatible.
- Track cluster-link identity through `State`, `Serving`, and `Draining` in `rs/moq-relay/src/shutdown.rs`: dialed links already set `Serving::link = true` via `serve_link()`, and accepted sessions learn `token.link.is_some()` after authentication in `rs/moq-relay/src/connection.rs` (mark accepted peer links so `Draining::drop` increments `state.forced_links` at the same deadline check where it increments `state.forced`, keeping `forced_links <= forced`).
- Update relay drain summary logging if it logs `forced` so operators see both counts.
- Add deterministic mocked-clock tests in `rs/moq-relay` covering:
  - a drain where only cluster links (dialed and accepted) remain open at the deadline (`forced == forced_links`, zero forced clients);
  - a drain where a client ignores GOAWAY until the deadline (`forced == 1`, `forced_links == 0`, plus a mixed client + link case).
- Verify `just api-diff --deny --changed=origin/release rust` (additive only).

Public API: additive `pub forced_links: usize` field on `#[non_exhaustive]` `moq_relay::shutdown::Drained`. Wire: none.

## Closes

- [#12472](https://github.com/moq-dev/moq/issues/12472)
