# [M] Drop lite-01 through lite-04 in js/net

## Goal

Remove `moq-lite-01` through `moq-lite-04` (`DRAFT_01`..`DRAFT_04`) from `js/net` (along with the `lite-01`/`02` branch that keeps the bidirectional SETUP stream open, pre-TRACK-stream framing, no-setup draft paths, pre-datagram gates, and their tests), keeping `lite-05`, `lite-06`, `lite-07`, and all IETF `draft-18+` versions (`DRAFT_18`, `DRAFT_20`, `DRAFT_22`, `DRAFT_23`) in `js/net`, while leaving `rs/moq-net` unconditional across all 11 wire versions so relays preserve full backwards compatibility.

Non-goals: dropping any version from `rs/moq-net` or `moq-relay`; dropping IETF `draft-18` or newer from `js/net`; dropping `lite-05` or newer from `js/net`; removing `exchangeSetup` (the IETF draft-18+ SETUP handshake) or the `moql` bidirectional SETUP negotiation used by peers without a WebTransport subprotocol (such as Firefox 153 to 154) to negotiate `lite-05+`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Wire versions: ✅ drop `Lite01..04` in `js/net` only while keeping `Lite05/06/07` and IETF `18+` in `js/net`, and leaving `rs/moq-net` unconditional for all 11 versions so relays stay fully backwards-compatible (rejected: dropping IETF `Draft18/20` or all IETF in JS/Rust; gating legacy versions behind a Cargo feature in `rs/moq-net`; dropping `Lite05` in `js/net`; keeping `Lite01..04` in `js/net`).
- Maintenance-burden check (verified 2026-11-28 before creating this quest, per the maintainer's condition "only delete these old lite versions if they're a maintenance burden"): `DRAFT_01`..`04` span 20+ files in `js/net/src` (320 direct enum hits: `DRAFT_01` 75, `DRAFT_02` 87, `DRAFT_03` 71, `DRAFT_04` 87) plus four version predicates that exist only to distinguish `<= 04` from `>= 05` (`hasTrackStream` 24, `hasDatagrams` 17, `hasProbeRtt` 10, `hasSetupStream` 9), and inflate the shipped `@moq/net` bundle size (which grew +21% and is tracked in [audit-cost](/quest/m3/audit-cost.md)).

Scope and guidance:

- Remove `DRAFT_01`, `DRAFT_02`, `DRAFT_03`, `DRAFT_04` from `js/net/src/lite/version.ts` and collapse the predicates that only existed to gate `<= 04` vs `>= 05` (`hasTrackStream`, `hasSetupStream`, `hasProbeRtt`, `hasDatagrams`).
- **Keep both SETUP exchanges for retained drafts:**
  - Keep `exchangeSetup` (`js/net/src/connection/handshake.ts`, called by `connect.ts` and `accept.ts`), which is the IETF draft-18+ SETUP handshake.
  - Keep the `moql` bidirectional SETUP negotiation in `connect.ts` and `accept.ts` (including its lite-02 SETUP wire framing even after the `DRAFT_02` enum entry is removed) so browsers and peers that open WebTransport without a subprotocol (such as Firefox 153 to 154) still negotiate `lite-05`, `lite-06`, or `lite-07`. Offer only `lite-05+` in that negotiation and drop only the branch where `handsOff` returns `false` (which kept the bidi SETUP stream open for `lite-01`/`02`).
- Update `js/net` unit tests and sweep stale `moq-lite-01..04` references across the repo (`git grep 'moq-lite-0[1-4]'`), including `js/net/src/connection/stats.ts`, `js/qmux` docs and tests (`js/qmux/src/session.ts`), and `test/smoke` (`test/smoke/clients/js/jsdelivr/setup.js`).
- **Preserve released-client wire-compat coverage:** in `test/wire-compat` and `test/interop`, apply exceptions only to cells running the checkout's JavaScript client (testing `lite-05`..`lite-07` and `draft-18`..`draft-23`), retain legacy `lite-01`..`lite-04` cells for released JavaScript clients and Rust clients against the relay so relay regressions affecting deployed readers stay caught, and keep full IETF coverage in Interop.
- Document the dropped legacy `moq-lite-01..04` client versions in `js/net`'s `MIGRATE.md` and PR Impact section. This quest sits in `m4` (behind `0.22.0`) and waits to be sorted into `m3` (breaking API and wire changes) when `m4` shifts at a cycle cut (`/quest/m4/cycle-cut.md`, `quest/m4/README.md`).
- Measure before/after `js/net` LOC and brotli bundle size (`sh/size/bundles.ts`), and run `just check` and `just test interop --all`.

Public API / Wire: breaking wire-compat removal of `moq-lite-01` through `moq-lite-04` in `@moq/net` (clients only; `rs/moq-net` and `moq-relay` unchanged).

## Related

- [Audit build and CI cost](/quest/m3/audit-cost.md) - tracks `@moq/net` shipping bundle size growth
- [Prune and consolidate js/net tests](/quest/0.22.0/prune-tests/js-net.md) - complementary `js/net` test reduction
- [@moq/net runs the Rust model in the browser](/quest/m5/rs2ts-js.md) - longer-term replacement of hand-written `@moq/net`
