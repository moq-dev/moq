# [S] Replace ambiguous Time.Timestamp.now() with explicit epoch constructors across Rust and JS

## Goal

Delete the bare `Time.Timestamp.now()` helper in `@moq/net` (`js/net/src/time.ts:101-104`) and replace it with explicit, self-documenting epoch constructors (`fromInstant`, `fromWall`, `fromDuration` / Rust `from_instant`, `from_wall`, `from_duration` or equivalent explicit pair) mirrored across `rs/moq-net` and `js/net` (`@moq/net`). Today `Time.Timestamp.now()` returns monotonic milliseconds since `Instant.ZERO` (and has no Rust counterpart on `moq_net::Timestamp`), yet the bare name `.now()` misleads readers into assuming wall time (even `js/json/MIGRATE.md:10` misdescribed `Time.Timestamp.now()` as "stamping wall time"). Making the epoch explicit at every call site eliminates wall-vs-monotonic confusion while preserving every existing caller's actual epoch.

Non-goals: changing wire timestamp varint encoding, changing `@moq/clock`'s `Instant` / `Wall` separation, changing existing monotonic callers (`js/room/src/{chat,metadata}.ts`) onto wall-clock epochs, or editing already-published sections of `js/json/MIGRATE.md` (which `sh/migrate.sh` forbids; put the `0.22 -> 0.23` migration note in PR `## Impact`).

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ delete ambiguous `Time.Timestamp.now()` in `@moq/net` and mirror explicit epoch constructors (`fromInstant`, `fromWall`, `fromDuration`) across Rust and JS so callers always declare whether a timestamp comes from a monotonic `Instant`, a `Duration`, or a Unix `Wall` clock (rejected: keeping bare JS-only `Time.Timestamp.now()`).

Steps:

1. **Audit and mirror explicit epoch constructors (`rs/moq-net/src/time.rs`, `js/net/src/time.ts`)**:
   - Inspect `moq_net::Timestamp` constructors in `rs/moq-net/src/time.rs` and `Time.Timestamp` in `js/net/src/time.ts`.
   - Remove `Time.Timestamp.now()` from `js/net/src/time.ts`.
   - Expose symmetric, self-documenting epoch constructors across Rust and JS (`fromInstant` / `from_instant` relative to `Instant.ZERO` or a base `Instant`, `fromDuration` / `from_duration`, and `fromWall` / `from_wall` from `Wall`) so every call site states its epoch explicitly.
2. **Migrate in-repo callers without changing their epochs**:
   - Update `js/room/src/chat.ts:57,67`, `js/room/src/metadata.ts:258`, and any other `Time.Timestamp.now()` callers across `js/` and `doc/` to use the explicit **monotonic** constructor (`Time.Timestamp.fromInstant(Clock.now())` or `Time.Timestamp.fromDuration(Clock.now().since(Instant.ZERO))`), preserving their existing monotonic epoch (do NOT switch them to `Wall.now()`).
   - Regenerate `js/net/api/index.api.md` via `just js fix`. Do NOT edit the already-published `## 0.4 -> 0.22` section of `js/json/MIGRATE.md` (`sh/migrate.sh` checks published `MIGRATE.md` sections); document the removal of `Time.Timestamp.now()` and its explicit monotonic/wall replacements under PR `## Impact` for the `0.23` `MIGRATE.md` cut.
3. **Verify**:
   - Add unit tests in `rs/moq-net` and `js/net` verifying round-trip conversions and bounds for `fromInstant`, `fromDuration`, and `fromWall`.
   - Mark the PR title with `!` and run `just check`.

Public API: breaking removal of `Time.Timestamp.now()` in `@moq/net` and symmetric explicit epoch constructors across `moq-net` and `@moq/net`. Wire: none.
