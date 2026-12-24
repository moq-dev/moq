# [XS] Widen @moq/auth RefusalSchema and emit limit on outcomes.json in 0.23

## Goal

Complete the breaking `0.23` half of [auth-limit-refusal-reason.md](/quest/0.22.x/auth-limit-refusal-reason.md): add `"limit"` to `@moq/auth`'s `RefusalSchema.reason` union (matching Rust's `moq_auth::refusal::Reason::Limit`), and delete the `0.22.x` `TEMPORARY MIGRATION` shim in `rs/moq-stats/src/produce.rs` so `outcomes.json` emits `"limit"` on individual `Outcome::Refused` records now that `0.22.x`+ readers carry `#[serde(other)]` and `z.catch(..., "refused")`.

Non-goals: any change to `moq-auth` Rust types, `moq-relay` session/HTTP status mappings, or `sessions_refused.limit` aggregate counters (already landed in `0.22.x`).

## Plan

Follows the `phase = "additive"` -> `phase = "breaking"` split established in [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696#issuecomment-7501417169) ([auth-embedded-transport.md](/quest/0.23/auth-embedded-transport.md)) and `AGENTS.md`'s temporary migration shim rule for `0.22.x` -> `0.23`.

Steps:
- `js/auth/src/contract.ts`: add `"limit"` to `RefusalSchema.reason`'s `z.enum(...)` (keeping `z.catch(..., "refused")`) and remove the `0.22.x` Rust/JS difference comment.
- `js/auth/src/contract.test.ts`: expect `RefusalSchema.parse({ reason: "limit" })` to return `{ reason: "limit" }`.
- Refresh `js/auth/api/index.api.md` and add a `0.23` note in `js/auth/MIGRATE.md` that exhaustive `switch` / `Record<Refusal["reason"], ...>` callers must handle `"limit"`.
- `rs/moq-stats/src/produce.rs`: delete the `TEMPORARY MIGRATION` shim in `OutcomeTrack::write` that mapped `RefusalKind::Limit` to `RefusalKind::Refused` on `outcomes.json`, and update the `rs/moq-stats` test to assert `"limit"` round-trips on `outcomes.json`.
- Remove the `0.22.x` compatibility caveats from `doc/bin/relay/auth.md`, `doc/lib/js/auth.md`, and `doc/concept/stats.md`.
- Run `just check` and `just api-diff js` (PR title takes `!` for the `@moq/auth` union widening).

Public API: breaking for `@moq/auth` (`Refusal["reason"]` gains `"limit"`). Wire: `outcomes.json` individual `Outcome::Refused` frames now emit `"limit"` directly (handled by `0.22.x`+ `moq-stats` and `@moq/stats` readers via `#[serde(other)]` / `z.catch`).

## Required

- [Add limit refusal reason across moq-auth, moq-net, moq-relay, and stats](/quest/0.22.x/auth-limit-refusal-reason.md) - lands `Reason::Limit`, `RefusalKind::Limit`, reader fallbacks, and the temporary `outcomes.json` compatibility shim in `0.22.x`

## Related

- [Add embedded to the @moq/auth Transport union](/quest/0.23/auth-embedded-transport.md) - sibling `0.23` `@moq/auth` Zod union widening
