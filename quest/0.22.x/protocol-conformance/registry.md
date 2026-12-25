# [M] Check wire constants, limits, and draft tables against vectors/protocol/

## Goal

Place shared wire identifiers, error codes, ALPNs, and resource limits for `moq-lite`, IETF `moq-transport`, QMux, and LOC in checked declarative manifests under `vectors/protocol/`, verified by Rust unit tests, JS unit tests, and a fast Python linter over `drafts/*.md` tables so constant, limit, and error-code drift fails locally in `just check` and `just ci`.

Non-goals: generating `.rs`, `.ts`, or `.md` source files from the manifests; replacing `rs/moq-auth/tests/corpus.json` or `rs/hang/fixtures/catalog-fields.json`.

## Plan

Decided 2026-12-24 (maintainer, wire parity audit): ✅ use a checked declarative registry (`vectors/protocol/*.json` asserted by Rust/TS tests plus a Python linter over `drafts/*.md` tables) with zero build-step codegen so it stays lightweight and survives `0.23` JS retirement cleanly (rejected: code generation emitting Rust/TS const modules and draft tables).

Steps:

1. **Create `vectors/protocol/{lite,ietf,qmux,loc}.json`**:
   - Capture every shared wire registry and bound currently duplicated across Rust, JS, and drafts:
     - `lite.json`: ALPNs/versions, bidi/uni stream types, setup parameter IDs, session & stream error codes, and limits (`MAX_MESSAGE_SIZE = 65535`, `MAX_REASON = 8192`, `MAX_VERSIONS = 128`, `Group::MAX_SIZE = 27`, and shared session limits `announces`, `announce_bytes`, `tracks`).
     - `ietf.json`: ALPNs/versions, setup options, message/stream types, message parameter IDs, track/object property IDs (including Mandatory Track Property range `0x4000..=0x7FFF` and `DYNAMIC_GROUPS = 0x30`), session/stream/request error codes (including `REQUEST_ERROR` `UNSUPPORTED_EXTENSION = 0x33`, never a `moq-lite` stream code), and limits (`MAX_PROPERTIES = 64`, `MAX_PARAMETERS = 64`, `MAX_KVP_VALUE_LEN = 65535`, `MAX_OBJECT_EXTENSIONS = 65536`).
     - `qmux.json`: ALPNs/versions, transport parameter IDs (`MAX_RECORD_SIZE`, `MAX_DATAGRAM_FRAME_SIZE`, etc.), and `DEFAULT_MAX_RECORD_SIZE = 16382`.
     - `loc.json`: property IDs (`0x08` Timescale, `0x10` Timestamp, `0x06` draft-03 Timestamp).
2. **Rust & JS constant assertions**:
   - Add lightweight unit tests in `rs/moq-net`, `rs/kuic`, `rs/moq-mux`, `js/net`, `js/qmux`, and `js/hang` that `include_str!` / read the relevant `vectors/protocol/*.json` and assert every live constant, error-code mapping, and limit equals the manifest (replacing brittle `"Mirrors rs/moq-net"` comments).
3. **Draft table linter (`sh/protocol-registry.py`)**:
   - Parse the Markdown registry tables in `drafts/draft-lcurley-moq-lite.md` and `drafts/draft-lcurley-qmux-websocket.md` (and key bounds in `rs/moq-net/INTEROP.md`) and assert exact code/name parity against `vectors/protocol/*.json`, following `sh/rs/stats-docs.py`'s pattern.
   - Wire into `rs/xtask/src/jobs.rs` (`just rs lint`) and `sh/js/workspace.py` (`just js check`), add unit tests `sh/protocol-registry.test.py`, register the test in `quest.toml` and `sh/gh/test.txt`, and verify with `python3 sh/quest-tasks.test.py` and `just ci`.

Public API: none. Wire: none.

## Required

- [Fix JS @moq/net IETF control validation, Mandatory Track Properties, and DoS caps](/quest/0.22.0/js-net-ietf-control-and-limits.md) - aligns JS IETF error codes, parameter names, and 64-entry caps before asserting them
- [Fix JS @moq/net moq-lite validation, consumeBroadcast paths, and NotFound errors](/quest/0.22.0/js-net-lite-validation-and-errors.md) - aligns JS `Group` 27-byte cap before asserting it
- [Fix Rust wire validation gaps in moq-net and moq-mux LOC](/quest/0.22.0/rs-wire-validation-parity.md) - aligns Rust `CLIENT_SETUP` 128-version cap before asserting it
