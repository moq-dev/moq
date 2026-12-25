# [S] Fix Rust wire validation gaps in moq-net and moq-mux LOC

## Goal

Close the verified Rust codec validation gaps in `rs/moq-net` (`AUTH_ERROR` `u32` code bound, legacy `CLIENT_SETUP` 128-version cap, Draft-22 gating on `EndOfRange.TimedOut`, and duplicate `FILL_PARAMETERS` rejection) and reject duplicate timing properties in both Rust `rs/moq-mux` and JS `js/hang` LOC decoders while documenting JS's intentional `u53` LOC timestamp bound.

Non-goals: changing JS `@moq/hang` `Loc.Frame.timestamp` from `number` to `bigint` before `0.23` (`rust2-wasm` delivers full `u64` support), or changing any public Rust API.

## Plan

Decided 2026-12-24 (maintainer, wire parity audit): ✅ enforce `AUTH_ERROR.code` as `u32`, gate `EndOfRange.TimedOut` (`0x20C`) on Draft-22+, reject duplicate `FILL_PARAMETERS` and duplicate LOC timing properties in both Rust and JS, cap legacy `CLIENT_SETUP` versions at 128, and document JS's `u53` LOC bound instead of breaking `@moq/hang` in `0.22.x` (rejected: breaking `@moq/hang` `timestamp: number` in `0.22.x`; leaving `EndOfRange.TimedOut` permissive on Draft-18).

Steps:

1. **`moq-lite` `AUTH_ERROR` `u32` check (`rs/moq-net/src/lite/auth.rs:99,125-145`)**:
   - `rs/moq-net/src/lite/` is `pub(crate)`; narrow `AuthError.code` to `u32` (or validate `u32::try_from` on decode and encode) returning `DecodeError::InvalidValue` / `ProtocolViolation` when `> u32::MAX`, matching `drafts/draft-lcurley-moq-lite.md:1043` and `js/net/src/lite/auth.ts:132`.
2. **Legacy `CLIENT_SETUP` version cap (`rs/moq-net/src/coding/version.rs:48`)**:
   - Reject version lists with more than `128` entries (matching `MAX_VERSIONS = 128` in `js/net/src/lite/compat.ts:6,60`).
3. **IETF fetch & filter validation (`rs/moq-net/src/ietf/`)**:
   - Gate `EndOfRange.TimedOut` (`0x20C`) decode on Draft-22+ in `rs/moq-net/src/ietf/fetch.rs:525,646` (refusing `0x20C` on Draft-18).
   - Reject duplicate `FILL_TIMEOUT` (`0x0A`) and `SUBSCRIBER_PRIORITY` (`0x20`) inside `FILL_PARAMETERS` in `rs/moq-net/src/ietf/filter.rs:413-466` (matching the existing duplicate rejection for `LOCATION_FILTER` and `GROUP_ORDER`).
4. **LOC duplicate timing properties & `u53` doc (`rs/moq-mux/src/container/loc/frame.rs:91`, `js/hang/src/container/loc.ts:111-117`)**:
   - Reject duplicate `0x08` (Timescale), duplicate `0x10` (Timestamp), duplicate `0x06` (draft-03 Timestamp), and combined `0x06`+`0x10` properties in both Rust and JS decoders.
   - Document JS `@moq/hang`'s `u53` (`Number.MAX_SAFE_INTEGER`) LOC timestamp/timescale bound in `js/hang/src/container/loc.ts` and `js/net/INTEGERS.md`.
5. Add unit tests for every case and run `just ci`.

Public API: none. Wire: enforces existing `draft-lcurley-moq-lite`, `moq-transport`, and LOC bounds strictly.

## Related

- [Split moq-net's largest production monoliths](/quest/0.22.0/split-moq-net/README.md) - touches `rs/moq-net/src/{lite,ietf}`
- [Fix JS @moq/net IETF control validation, Mandatory Track Properties, and DoS caps](/quest/0.22.0/js-net-ietf-control-and-limits.md) - JS counterpart for IETF fetch/filter fixes
