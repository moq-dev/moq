# [M] Fix JS @moq/net IETF control validation, Mandatory Track Properties, and DoS caps

## Goal

`@moq/net`'s IETF `moq-transport` engine matches `rs/moq-net` and `rs/moq-net/INTEROP.md` on request-ID parity and `GOAWAY` validation across all supported drafts and roles, rejects unknown Mandatory Track Properties (`0x4000..=0x7FFF`) on `SUBSCRIBE_OK`, `FETCH_OK`, and `TRACK_STATUS_OK` as `StreamCode.NotSupported`, bounds peer parameter/property counts and 64-bit delta arithmetic without quadratic scans, and closes the remaining IETF decode mismatches.

Non-goals: advertising or bounding `MAX_REQUEST_UPDATES` in JS (deferred ahead of `0.23`'s JS protocol retirement), implementing `SUBSCRIBE_TRACKS` listing in JS, or changing public `@moq/net` APIs.

## Plan

Decided 2026-12-24 (maintainer, wire parity audit): ✅ fix shipped `0.22.x` JS IETF security, DoS, and conformance bugs now, gate `EndOfRange.TimedOut` (`0x20C`) decoding on Draft-22+, and skip JS `MAX_REQUEST_UPDATES` ahead of `0.23` JS retirement (rejected: skipping JS parity completely; implementing JS `MAX_REQUEST_UPDATES` in `0.22.x`; keeping `EndOfRange.TimedOut` permissive on Draft-18).

Steps:

1. **Request ID & `GOAWAY` validation (`js/net/src/ietf/connection.ts`)**:
   - Extend `#request()` (`connection.ts:512-525`) beyond `this.#client && this.#session.version === Version.DRAFT_18` to enforce peer Request ID parity (`even` client / `odd` server), `< 2^62`, and `GoingAway` cutoff on every bidi request across Draft-18, Draft-20, Draft-22, and Draft-23 in both client and server roles (mirroring `rs/moq-net/src/ietf/control.rs:49-60` and `session.rs:1658`).
   - Route `SUBSCRIBE_TRACKS_ID` (`connection.ts:441-457`) through `#request()` instead of bypassing request-ID and `GoingAway` checks.
   - In `#runGoAway` (`connection.ts:616-651`), close the session with `ProtocolViolation` when a client sends a non-empty `newSessionUri` (matching `rs/moq-net/src/ietf/session.rs:1788` and `INTEROP.md:28`).
2. **Bounded counts, 64-bit overflow checks, and linear dedup**:
   - Cap IETF Message Parameters (`js/net/src/ietf/parameters.ts:479`) and Track Properties (`js/net/src/ietf/properties.ts:126`) at `64` entries (matching `rs/moq-net/src/ietf/parameters.rs:410` and `properties.rs:23,179`).
   - Enforce 64-bit unsigned overflow checks (`> (1n << 64n) - 1n` or `u62` ceiling where applicable) on delta-encoded IDs and group arithmetic in `parameters.ts`, `properties.ts`, `object.ts:99`, and `filter.ts` (matching Rust `checked_add`).
   - Replace the $O(n^2)$ `tokens.slice(0, i).some(...)` scan in `unique(tokens)` (`js/net/src/ietf/token.ts:93`) with linear `Set`-based deduplication.
3. **Mandatory Track Properties, `DYNAMIC_GROUPS`, object/fill properties, and draft gating**:
   - Reject unknown Mandatory Track Properties (`0x4000..=0x7FFF`) received on `SUBSCRIBE_OK`, `FETCH_OK`, and `TRACK_STATUS_OK` by failing the local read with `StreamCode.NotSupported` and cancelling (matching Rust; never reset a stream with `0x33`, which means `NOT_FOUND` in `moq-lite`'s stream code registry). JS already declines incoming `PUBLISH` with `not_supported` (`js/net/src/ietf/subscriber.ts:2042`); also map incoming `REQUEST_ERROR` `0x33` (`UNSUPPORTED_EXTENSION`) to `StreamCode.NotSupported` in `js/net/src/ietf/error.ts` (matching `rs/moq-net/src/ietf/error.rs:336`).
   - Validate `DYNAMIC_GROUPS` (`0x30`) as `0 | 1` in `js/net/src/ietf/properties.ts` (matching `rs/moq-net/src/ietf/properties.rs:47,255,421`).
   - Reject duplicate `PRIOR_OBJECT_ID_GAP` (`0x3e`) and `flate::INFLATED` (`0x40b6e`) in `decodeProperties` (`js/net/src/ietf/object.ts:99-114`), duplicate `FILL_TIMEOUT` (`0x0A`) and `SUBSCRIBER_PRIORITY` (`0x20`) in `js/net/src/ietf/filter.ts:355-356`, and `EndOfRange.TimedOut` (`0x20C`) when decoding Draft-18 in `js/net/src/ietf/object.ts:723-724`.
   - Rename misnamed `MSG_PARAM_MAX_CACHE_DURATION` (`js/net/src/ietf/parameters.ts:20`) to `MSG_PARAM_RENDEZVOUS_TIMEOUT`, and fix the misleading error in `js/net/src/ietf/subscriber.ts:893` so it says `@moq/net` does not support track listing over `moq-transport` (rather than claiming `moq-lite-07` is required).
4. Add concise targeted regression checks in the single retained IETF codec/control test file kept by `/quest/0.22.0/test-consolidation/js-net-pre-cutover.md` (do not add new per-draft test files that the pre-cutover trim deletes; exhaustive cross-language vectors live in `vectors/wire/ietf.json` and `vectors/state/control.json`) and run `just ci`.

Public API: none. Wire: aligns JS IETF validation with `rs/moq-net` and `rs/moq-net/INTEROP.md`.

## Related

- [Pre-cutover trim of js/net ietf, resume, and reload test bloat](/quest/0.22.0/test-consolidation/js-net-pre-cutover.md) - trims `js/net/src/ietf/` unit tests down to one retained smoke file
- [Fix Rust wire validation gaps in moq-net and moq-mux LOC](/quest/0.22.0/rs-wire-validation-parity.md) - Rust counterpart for `EndOfRange.TimedOut` and `FILL_PARAMETERS` duplicates
