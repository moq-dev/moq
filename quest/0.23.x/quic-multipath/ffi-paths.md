# [M] Expose multipath lifecycle and stats in moq-ffi and active bindings

## Goal

`rs/moq-ffi` and all active language wrappers (`py/`, `cpp/`, and generated
`c/`) expose opt-in QUIC multipath configuration (`max_paths`), runtime path
management (open by interface name/index or platform network handle, re-role
between `Available` and `Backup`, close/abandon), path lifecycle state, and
per-path stats alongside session totals. Platforms without path routing yet
fail loud when asked to open an extra path, and mobile quests
([android](/quest/0.23.x/quic-multipath/android.md),
[ios](/quest/0.23.x/quic-multipath/ios.md)) build directly on this shared FFI
surface.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan`): ✅ expose multipath in
`moq-tokio` and `moq-ffi` (updating active `py/`, `cpp/`, and generated `c/`
wrappers per `AGENTS.md`), providing one shared UniFFI surface before mobile
platform work (rejected: Rust-only mobile APIs without `moq-ffi`).

- Mirror `moq-tokio`'s network-path types and method names cleanly in
  `rs/moq-ffi` (keeping network path names distinct from broadcast `Path` and
  leaving `rs/libmoq` untouched per `rs/moq-ffi/AGENTS.md`):
  - Do **not** add fields to existing UniFFI records (`MoqQuicConfig`,
    `MoqClientConfig`, or `MoqConnectionStats`), because `sh/api-diff` treats
    any new field or enum variant inside an existing declaration as breaking
    during `0.23.x`'s `additive` phase (`rs/moq-ffi/AGENTS.md`).
  - Expose multipath configuration through additive object methods on
    `MoqClient` (for example `set_max_paths` and `add_path` called before
    `connect`, or a dedicated additive `MoqClient` constructor/builder method),
    keeping multipath off by default.
  - Expose runtime path control and inspection through new methods on
    `MoqSession` (`open_path`, `set_path_status`, `abandon_path`, `paths`)
    returning new UniFFI record/enum types (e.g., `MoqNetworkPath`,
    `MoqNetworkPathStatus`, `MoqNetworkPathStats`: RTT, bytes sent/received,
    losses, role, active flag) rather than altering `MoqConnectionStats`.
- Update active wrappers (`py/`, `cpp/`, and generated `c/`) together with
  compile/runtime tests, verifying Linux two-interface tests (or fail-loud
  unsupported-platform errors where only one interface exists) and verifying
  `just go check` plus Swift/Kotlin compile compatibility per
  `rs/moq-ffi/AGENTS.md`.
- Keep all additions strictly semver-additive on `0.23.0`'s UniFFI exports
  (`just api-diff --deny` passes).

Public API: strictly semver-additive in `rs/moq-ffi`, `py/`, `cpp/`, and `c/`.
Wire: none.

## Required

- [moq-tokio and moq publish open extra paths on Linux](/quest/0.23.x/quic-multipath/client-linux.md) - `moq-tokio` session path handle, lifecycle enum, and per-path stats API
