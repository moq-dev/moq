# [M] Add strict decode mode to moq-json/@moq/json and raw UTF-8 decode hook in @moq/json

## Goal

Add an opt-in fail-closed decode-error policy (`strict`) to `moq-json` and `@moq/json` snapshot consumers (failing closed on corrupt frames, invalid deltas, or `max_size` violations while still letting transport group loss rejoin normally), and add a raw UTF-8 decode hook `(bytes: Uint8Array) => T` in `@moq/json` for lossless 64-bit integer decoding that stays compatible with the upcoming `rattle/moq_json` WASM cutover.

Non-goals: breaking default skip-and-log snapshot consumer behavior; threading JavaScript `BigInt` through `@moq/json`'s `merge`, `diff`, `stringify`, or duplicate-key `check` internals; changing wire or RFC 7396 delta formats.

## Plan

Decided 2027-01-02 (afk, /quest-afk): add opt-in `strict` fail-closed mode on `snapshot::Consumer` (leaving transport group loss to normal rejoin) plus a raw UTF-8 decode hook `(bytes: Uint8Array) => T` in `@moq/json` rather than polluting JS `merge`/`diff`/`stringify`/`check` with `BigInt` - keeps `@moq/json`'s JSON core simple and directly compatible with the upcoming `rattle/moq_json` WASM cutover while giving control/fencing tracks lossless `u64` decoding and fail-closed safety (alternatives: full JS `BigInt` + ES2025 `context.source` reviver throughout `@moq/json`, or `strict`-only forcing callers onto string IDs).

### Verified baseline on `main`

- `rs/moq-json/src/snapshot/consumer.rs:19-30,198-226`: `Config` has `max_size` and `subscription`, and `snapshot::Consumer` logs a warning and skips any group whose frame fails to decode, fails to apply a delta, or exceeds `max_size`.
- `js/json/src/snapshot/consumer.ts:27-30,205-250`: mirrors Rust's skip-and-warn behavior on corrupt frames, duplicate keys, invalid deltas, and `maxSize` violations.
- `js/json/src/parse.ts:16-26,103-117`: decodes UTF-8 and runs plain `JSON.parse(text)` with colon-count duplicate-key verification, losing precision on 64-bit integers above `2^53 - 1`.

### Implementation steps

1. **Opt-in `strict` mode in `rs/moq-json` and `js/json`:**
   - Add an additive `strict: bool` (default `false`) option/builder on `moq_json::snapshot::Config` and `@moq/json` `Snapshot.Consumer` props (`strict?: boolean`, default `false`).
   - When `strict` is enabled, any decode error (invalid UTF-8, malformed JSON, duplicate key, invalid RFC 7396 delta, or `max_size`/`maxSize` violation on either raw frame or reconstructed JSON) immediately fails closed and surfaces an error on the consumer (marking the consumer closed/errored with clean teardown and zero stranded waiters) instead of warning and skipping the group.
   - Keep transport-level group loss/gaps (e.g. a dropped or evicted group from the network/relay) triggering normal snapshot rejoin even in `strict` mode so transient packet loss does not falsely trip the corrupt-peer guard.
2. **Raw UTF-8 decode hook `(bytes: Uint8Array) => T` with raw-token RFC 7396 merge in `@moq/json`:**
   - Add an additive decode hook (e.g. `decode?: (bytes: Uint8Array) => T`) on `@moq/json` `Snapshot.Consumer` that receives the reconstructed compact JSON UTF-8 bytes so callers can parse 64-bit integers (`u64::MAX`, `2^53 + 1`, `BigInt`, custom schema parsers) without precision loss and without forcing `BigInt` into `js/json/src/{merge,diff,stringify,check}.ts`.
   - **Explicit raw-token merge path when `decode` is set:** Because `js/json/src/merge.ts` (`Merged`) merges values already parsed via `JSON.parse` (which rounds integers `> 2^53 - 1` before any hook runs), implement a self-contained raw-token RFC 7396 merge path used ONLY when `decode` is configured: parse incoming snapshot/delta UTF-8 frames into an object tree whose non-object leaves (`number`, `string`, `boolean`, `array`) store their exact validated raw UTF-8 JSON token text (never converting numbers through JS `Number`), apply RFC 7396 recursive object merge / `null` deletion while tracking exact compact UTF-8 byte length against `maxSize`, and emit compact UTF-8 bytes directly to `decode(bytes)`. This preserves lossless 64-bit integers across both full snapshots and arbitrary RFC 7396 delta updates while exposing the exact `(bytes: Uint8Array) => T` boundary that `0.24`'s `rattle/moq_json` WASM core can back directly.
   - Enforce `maxSize`, UTF-8 validity, malformed-JSON, and duplicate-key checks before invoking `decode`, and surface hook exceptions as decode errors (respecting `strict`).
3. **Verification & negative controls:**
   - Add negative-control tests in `rs/moq-json` and `js/json`:
     - With `strict: true`, a corrupt JSON frame, duplicate key, invalid delta, or frame exceeding `max_size` / `maxSize` fails closed immediately (verified to silently skip when `strict: false`).
     - With `strict: true`, a transport-dropped group still rejoins cleanly on the next valid snapshot group without erroring.
     - With `@moq/json`'s raw UTF-8 decode hook, values containing `u64::MAX` (`18446744073709551615`) and `2^53 + 1` (`9007199254740993`) round-trip losslessly from a Rust producer (both full snapshot and subsequent delta update), verified to lose precision under default `JSON.parse`.
   - Update `js/json/api/index.api.md` and docs; run `just api-diff --deny --changed=origin/main`, `just rs fast moq-json`, `just js fast json`, and `just ci`.

Public API: additive (`strict` option on `moq_json::snapshot::Config` and `@moq/json` `Snapshot.Consumer`; raw UTF-8 `decode` hook in `@moq/json`). Wire: none.

## Closes

- [#15262](https://github.com/moq-dev/moq/issues/15262)

## Related

- [Spike Rattle moq-json core](/quest/0.23.x/rattle-moq-json-spike.md) - related `rattle/moq_json` spike sharing the raw-UTF-8 decode boundary
- [Graduate Hang streaming and MSF/JSON tracks to native Rattle](/quest/0.24/rattle-mux/hang-streaming-and-msf-json.md) - related `0.24` Rattle graduation replacing JS JSON internals behind the same API
