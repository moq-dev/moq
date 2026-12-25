# [M] Add hostile cross-language wire corpora for Lite, IETF, QMux, LOC, and JSON

## Goal

Extend the repo's cross-language corpus pattern (`rs/moq-auth/tests/corpus.json` and `rs/moq-net/fixtures/lite.json`) with shared positive and hostile wire fixtures under `vectors/wire/{lite,ietf,qmux,loc}.json` and `vectors/json/snapshot-limits.json`, replayed by both Rust and JS test suites to assert identical accept/reject outcomes and error classes (`ok`, `protocol_violation`, `stream_error`, `request_error`).

Non-goals: moving existing `rs/moq-net/fixtures/` or `rs/moq-auth/tests/` files (tracked in `/quest/0.24/repo-layout/vectors-and-test-layout.md`) or adding binary fixtures over 500 KiB.

## Plan

Steps:

1. **Define a uniform JSON vector format (`{ version, message, hex, outcome }`)** under `vectors/wire/` where `outcome` distinguishes `ok` (optional canonical re-encode hex) from expected rejection classes (`protocol_violation`, `stream_error(code)`, `request_error(code)`, `decode_error`), covering every hostile edge class the parity audit found:
   - `vectors/wire/lite.json`: `AUTH_ERROR` code `> u32::MAX` vs `u32::MAX`, `SETUP` `PARAM_PATH` matching Rust's `request_target` rule (`rs/moq-net/src/lite/setup.rs:356-367`: accepting `/room:1`, `/a:b@c`, and temporary relative `room` / `room/live?auth=a`, rejecting `foo:bar/baz`, `http://host`, and invalid/unescaped characters), `Group` header `27` bytes (3x 9-byte leading-ones varints accepted) vs `> 27` bytes (rejected), `CLIENT_SETUP` `> 128` versions, lite-07 duplicate range retunes, and `Setup` `Cost == 0`.
   - `vectors/wire/ietf.json`: `> 64` parameters or properties, 64-bit delta ID overflow, unknown Mandatory Track Property (`0x4000..=0x7FFF` -> `not_supported` track-property refusal on `SUBSCRIBE_OK`/`FETCH_OK`/`TRACK_STATUS_OK`, and `REQUEST_ERROR` `0x33` decoding to `NotSupported`), invalid `DYNAMIC_GROUPS` (`0x30` value `2`), duplicate `FILL_TIMEOUT`/`SUBSCRIBER_PRIORITY` in `FILL_PARAMETERS`, duplicate object properties (`PRIOR_OBJECT_ID_GAP`, `flate::INFLATED`), and `EndOfRange.TimedOut` (`0x20C`) rejected on Draft-18 vs accepted on Draft-22+.
   - `vectors/wire/qmux.json`: `MAX_RECORD_SIZE` ignored on `qmux-00` vs validated on `qmux-01`/`02`, and `Datagram::max_payload` exact values across varint boundaries (`cap = 63, 64, 65, 66, 16382, 16383, 16384, 16385, 2^53 + 100`).
   - `vectors/wire/loc.json`: valid frames plus duplicate `0x08` (Timescale), duplicate `0x10` (Timestamp), and mixed `0x06`+`0x10`.
   - `vectors/json/snapshot-limits.json`: multi-delta RFC 7396 merge sequences that stay within per-frame size limits while exceeding `maxSize`, verifying both Rust `moq_json::snapshot::Decoder` and JS `@moq/json` `Snapshot.Decoder` fail and clear state identically.
2. **Wire Rust and JS runners**:
   - Replay each corpus in `rs/moq-net`, `rs/kuic`, `rs/moq-mux`, `rs/moq-json` and `js/net`, `js/qmux`, `js/hang`, `js/json` unit tests (`sh/dispatch.sh` already triggers both `rs` and `js` on `vectors/`).
3. Run `just ci` and confirm both stacks pass every vector.

Public API: none. Wire: none.

## Required

- [Fix JS @moq/net IETF control validation, Mandatory Track Properties, and DoS caps](/quest/0.22.0/js-net-ietf-control-and-limits.md) - JS IETF hostile vectors pass only after these fixes land
- [Fix JS @moq/net moq-lite validation, consumeBroadcast paths, and NotFound errors](/quest/0.22.0/js-net-lite-validation-and-errors.md) - JS moq-lite hostile vectors pass only after these fixes land
- [Fix Rust wire validation gaps in moq-net and moq-mux LOC](/quest/0.22.0/rs-wire-validation-parity.md) - Rust `AUTH_ERROR`, `CLIENT_SETUP`, `FILL_PARAMETERS`, `EndOfRange.TimedOut`, and LOC vectors pass only after these fixes land
- [Fix Rust kuic::mux and JS @moq/qmux wire, datagram, and idle-timer parity](/quest/0.22.0/qmux-wire-and-timer-parity.md) - QMux `qmux-00` and `max_payload` vectors pass only after these fixes land
- [Add maxSize budget to JS @moq/json snapshots and reject start: null in Rust windows](/quest/0.22.0/json-snapshot-max-size-and-window-null.md) - JSON snapshot `maxSize` vectors pass only after this lands
