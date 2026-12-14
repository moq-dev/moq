# [XS] Add embedded to the @moq/auth Transport union

## Goal

`@moq/auth`'s `TransportSchema` (and so `Transport` and every `RequestSchema` event) includes `"embedded"`, matching Rust's `moq_auth::Transport::Embedded`, so a TypeScript auth server sees an embedder's session as `"embedded"` instead of `"unknown"`. This removes the one Rust/JS difference [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696) left in the request contract.

Non-goals: any Rust change, any change to how the relay sets `transport` or `identity`.

## Plan

Decided 2026-12-08 (maintainer, [decision on moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696#issuecomment-7501417169)): ✅ keep the TypeScript union unchanged while `version.json` is `phase = "additive"` and add `"embedded"` here in `0.23` (`phase = "breaking"`; rejected: holding moq-dev/moq#10696 until `phase = "breaking"`; counting a new member of a catch-guarded Zod enum as additive in `sh/api-diff/breaks.awk`). Widening the exported `Transport` type breaks a caller's exhaustive `switch` or `Record<Transport, ...>`, which `just api-diff --deny` refuses during the additive phase.

Steps:
- `js/auth/src/contract.ts`: add `"embedded"` to `TransportSchema`'s enum, before `"unknown"`, and replace the doc comment's note that the union lacks it with one line on what `embedded` means.
- `js/auth/src/contract.test.ts`: the embedded-session test expects `request.transport` to be `"embedded"`.
- Refresh `js/auth/api/index.api.md`.
- Delete the Rust/JS difference notes in `doc/lib/js/auth.md` and in `doc/bin/relay/auth.md`'s "Embedded transports" section.
- `js/auth/MIGRATE.md`: add a section for the `0.23` cut saying an exhaustive `switch` or `Record<Transport, ...>` over `Transport` needs an `"embedded"` arm.
- `just api-diff js` reports the `@moq/auth` break; the PR title takes `!`.

Public API: breaking for `@moq/auth` (`Transport` gains a member). Wire: none (Rust relays already send `"embedded"`).

## Waiting

- moq-dev/moq: [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696) adds `Transport::Embedded` and the notes this quest removes; check that it merged, or close this quest if it was closed unmerged.
