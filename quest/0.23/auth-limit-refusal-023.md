# [XS] Widen @moq/auth TransportSchema and RefusalSchema and emit limit on outcomes.json in 0.23

## Goal

Complete both `0.23` `@moq/auth` schema union widenings and the matching `outcomes.json` shim cleanup in one cohesive PR:

1. Add `"embedded"` to `@moq/auth`'s `TransportSchema` (matching Rust's `moq_auth::Transport::Embedded`, closing the Rust/JS difference left by [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696)).
2. Add `"limit"` to `@moq/auth`'s `RefusalSchema.reason` union (matching Rust's `moq_auth::refusal::Reason::Limit` from [moq-dev/moq#13501](https://github.com/moq-dev/moq/pull/13501)), and delete the `0.22.x` `TEMPORARY MIGRATION` shim in `rs/moq-stats/src/produce.rs` so `outcomes.json` emits `"limit"` on individual `Outcome::Refused` records now that `0.22.x`+ readers carry `#[serde(other)]` and `z.catch(..., "refused")`.

Non-goals: changing Rust `moq-auth` types, `moq-relay` session/HTTP status mappings, or `sessions_refused.limit` aggregate counters (already landed in `0.22.x`).

## Plan

Decided 2026-12-08 (`#10696`) and 2026-12-28 (`0.23` audit & roadmap plan): ✅ consolidate `auth-embedded-transport` and `auth-limit-refusal-023` into one `@moq/auth` `0.23.0` schema PR so both union widenings (`Transport` gains `"embedded"`, `Refusal["reason"]` gains `"limit"`) ship together with one `MIGRATE.md` entry.

Steps:

- **`js/auth/src/contract.ts`**:
  - Add `"embedded"` to `TransportSchema`'s enum before `"unknown"` and replace the doc note about the missing member with one line on what `"embedded"` means.
  - Add `"limit"` to `RefusalSchema.reason`'s `z.enum(...)` (keeping `z.catch(..., "refused")`) and remove the `0.22.x` Rust/JS difference comment.
- **`js/auth/src/contract.test.ts`**: expect embedded-session tests to decode `request.transport === "embedded"` and `RefusalSchema.parse({ reason: "limit" })` to return `{ reason: "limit" }`.
- **`rs/moq-stats/src/produce.rs`**: delete the `TEMPORARY MIGRATION` shim in `OutcomeTrack::write` that mapped `RefusalKind::Limit` to `RefusalKind::Refused` on `outcomes.json`, and update the `rs/moq-stats` test to assert `"limit"` round-trips on `outcomes.json`.
- **Docs & API snapshot**:
  - Refresh `js/auth/api/index.api.md` via `just js fix`.
  - Remove the `0.22.x` Rust/JS difference caveats from `doc/bin/relay/auth.md`, `doc/lib/js/auth.md`, and `doc/concept/stats.md`.
  - Mark the PR title with `!` and document both union widenings (`Transport` gains `"embedded"`, `Refusal["reason"]` gains `"limit"`) under `## Impact` for `MIGRATE.md`.
  - Run `just check` and `just api-diff js`.

Public API: breaking for `@moq/auth` (`Transport` gains `"embedded"` and `Refusal["reason"]` gains `"limit"`). Wire: `outcomes.json` individual `Outcome::Refused` frames emit `"limit"` directly (handled by `0.22.x`+ `moq-stats` and `@moq/stats` readers via `#[serde(other)]` / `z.catch`).
