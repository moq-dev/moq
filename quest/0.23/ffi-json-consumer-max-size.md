# [M] Expose JSON consumer max_size limits in moq-ffi and libmoq

## Goal

Expose configurable JSON consumer `max_size` limits across `moq-ffi` (UniFFI + Python, Go, Swift, Kotlin wrappers) and `libmoq` (C ABI) for snapshot, stream, and window consumers so non-Rust callers can override the `32 MiB` default (tightening for untrusted publishers or raising for trusted large documents).

Non-goals: landing breaking FFI/C struct changes in `0.22.x` (the `32 MiB` `MAX_GROUP_BYTES` default lands in `0.22.0` without API breaks) or changing JSON wire framing.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` and review): ✅ ship the `32 MiB` (`MAX_GROUP_BYTES`) default and incremental size-check accounting in `0.22.0` (`moq-json` / `@moq/json`), and expose explicit `max_size` override fields across `moq-ffi` and `libmoq` cleanly in `0.23` during `phase = "breaking"` instead of introducing temporary `0.22.x` additive shims (rejected: additive FFI shims in `0.22.x`; leaving FFI/C without overrides).

Verified state on `main` (`ca356acb19`):
- `rs/moq-ffi/src/json.rs:43-61,355-390`: `MoqJsonSnapshotConsumerConfig` exposes only `priority: i8` and `delay: Duration` (omitting `max_size`), while `MoqJsonStreamConsumer::new` (`rs/moq-ffi/src/json.rs:480-496`) and `MoqJsonWindowConsumer::new` (`rs/moq-ffi/src/json.rs:800-818`) take no config struct and hardcode `Default::default()`.
- `rs/libmoq/src/api.rs:5488-5555`: `moq_consume_json_snapshot`, `moq_consume_json_stream`, and `moq_consume_json_window` expose no config/limit arguments.
- Per `AGENTS.md` Cross-Package Sync, updates to `moq-ffi` must update every language wrapper (`py/moq-rs`, `kt/moq`, `go/wrapper`, `swift/Sources/Moq`) together.

Implementation:
- **UniFFI (`rs/moq-ffi/src/json.rs` + wrappers)**:
  - Add `#[uniffi(default = ...)] pub max_size: Option<u64>` (matching `moq-json`'s `32 MiB` default; document `None` semantics explicitly using a clean typed representation rather than a magic `0` sentinel per `AGENTS.md`, e.g., `Option<u64>` where absent uses default or an explicit unlimited variant/struct as appropriate for UniFFI).
  - Add matching optional consumer config structs for `MoqJsonStreamConsumer::new` and `MoqJsonWindowConsumer::new` (if `moq_json::{stream,window}::consumer::Config` carries size/record bounds, wire them through symmetrically).
  - Update Python (`py/moq-rs/moq/json.py`), Kotlin (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/json/Tracks.kt`), Go (`go/wrapper/json/json.go`), and Swift (`swift/Sources/Moq/Json.swift`) wrappers and tests, plus `rs/moq-ffi/MIGRATE.md`.
- **C ABI (`rs/libmoq/src/{api.rs,consume.rs}`)**:
  - Add an optional `const moq_json_consumer_options*` (or per-mode options struct with `max_size` + explicit boolean/optional flag, avoiding any `u64::MAX` sentinel per `AGENTS.md`) to `moq_consume_json_snapshot`, `moq_consume_json_stream`, and `moq_consume_json_window` (null pointer uses the `32 MiB` default).
  - Regenerate C header (`just rs check` / cbindgen) and document in `rs/libmoq/MIGRATE.md`.

Verification:
- Rust tests in `rs/moq-ffi` and `rs/libmoq` verifying tight `max_size` rejects oversized snapshots/deltas and higher `max_size` accepts large trusted documents.
- Wrapper tests across Python, Go, Swift, and Kotlin (plus `quest gate just test interop --all` per `AGENTS.md` `moq-ffi` rule).
- Run `quest gate just check`.

Public API: breaking in `0.23` (`MoqJsonSnapshotConsumerConfig` and `MoqJson{Stream,Window}Consumer::new` across `moq-ffi` + wrappers; `moq_consume_json_*` signatures in `libmoq`). Wire: none.

## Related

- [Default JSON snapshot max_size to 32 MiB and enforce size check incrementally in moq-json and @moq/json](/quest/0.22.0/security-hardening/json-snapshot-default-cap-and-incremental-sizing.md) - establishes the `32 MiB` default and incremental size-check accounting in `0.22.0`
