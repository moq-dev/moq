# [M] Drop lite-01 through lite-04 in js/net

## Goal

Remove `moq-lite-01` through `moq-lite-04` (`DRAFT_01`..`DRAFT_04`) from `js/net` (along with the legacy `moql` bidi setup / `exchangeSetup` / `handsOff` handshake, pre-TRACK-stream framing, no-setup draft paths, pre-datagram gates, and their tests), keeping `lite-05`, `lite-06`, `lite-07`, and all IETF `draft-18+` versions (`DRAFT_18`, `DRAFT_20`, `DRAFT_22`, `DRAFT_23`) in `js/net`, while leaving `rs/moq-net` unconditional across all 11 wire versions so relays preserve full backwards compatibility.

Non-goals: dropping any version from `rs/moq-net` or `moq-relay`; dropping IETF `draft-18` or newer from `js/net`; dropping `lite-05` or newer from `js/net`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Wire versions: ✅ drop `Lite01..04` in `js/net` only while keeping `Lite05/06/07` and IETF `18+` in `js/net`, and leaving `rs/moq-net` unconditional for all 11 versions so relays stay fully backwards-compatible (rejected: dropping IETF `Draft18/20` or all IETF in JS/Rust; gating legacy versions behind a Cargo feature in `rs/moq-net`; dropping `Lite05` in `js/net`; keeping `Lite01..04` in `js/net`).
- Maintenance-burden check (verified 2026-11-28 before creating this quest, per the maintainer's condition "only delete these old lite versions if they're a maintenance burden"): `DRAFT_01`..`04` span 20+ files in `js/net/src` (320 direct enum hits plus 24 `hasTrackStream`, 18 `exchangeSetup`, 17 `hasDatagrams`, 10 `hasProbeRtt`, 9 `hasSetupStream`, and 5 `handsOff` sites) and inflate the shipped `@moq/net` bundle size (which grew +21% and is tracked in [audit-cost](/quest/m3/audit-cost.md)).

Scope and guidance:

- Remove `DRAFT_01`, `DRAFT_02`, `DRAFT_03`, `DRAFT_04` from `js/net/src/lite/version.ts` and simplify the predicates that only existed to distinguish `<= 04` from `>= 05` (`hasTrackStream`, `hasSetupStream`, `hasProbeRtt`, `hasDatagrams`, plus `moql` bidi `exchangeSetup` / `handsOff` in `js/net/src/connection/`).
- Update `js/net` tests, `test/interop`, and `test/wire-compat` matrices so JS client cells test `lite-05`..`lite-07` and `draft-18`..`draft-23`, while Rust relay and Rust client cells continue covering all 11 versions.
- Document the dropped legacy `moq-lite-01..04` client versions in `js/net`'s `MIGRATE.md` / PR Impact section (this is a breaking wire-compat change in `@moq/net`, so it lands in the next breaking cycle after `0.22.0`).
- Measure before/after `js/net` LOC and brotli bundle size (`sh/size/bundles.ts`), and run `just check` and `just test interop --all`.

Public API / Wire: breaking wire-compat removal of `moq-lite-01` through `moq-lite-04` in `@moq/net` (clients only; `rs/moq-net` and `moq-relay` unchanged).

## Related

- [Audit build and CI cost](/quest/m3/audit-cost.md) - tracks `@moq/net` shipping bundle size growth
- [Prune and consolidate js/net tests](/quest/m4/prune-tests/js-net.md) - complementary `js/net` test reduction
- [@moq/net runs the Rust model in the browser](/quest/m5/rs2ts-js.md) - longer-term replacement of hand-written `@moq/net`
