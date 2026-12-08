# [M] Adapt moq-ffi and all language wrappers to single-session moq-net

## Goal

Update `rs/moq-ffi`, `rs/libmoq`, and every language wrapper (`py/`, `swift/`, `kt/`, `go/`, `dart/`, `cpp/moq/`, `c/`) to expose `moq-net`'s single-session API from [single-session moq-net](/quest/m3/kixel-net/single-session.md) per Cross-Package Sync, keeping `moq-ffi` focused on MoQ with no `kixel-net` routing or unicast FFI bindings.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the 6-language `moq-ffi` wrapper rollout out of [single-session moq-net](/quest/m3/kixel-net/single-session.md) so the core Rust/JS routing trait refactor lands independently without an `[XL]` cross-language diff (rejected: keeping all 6 language wrappers bundled inside `single-session.md`).

Steps:
- Adapt `rs/moq-ffi` and `rs/libmoq` to `moq-net`'s updated `Session` / single-session API without exposing `kixel-net` gossip or unicast primitives.
- Update every language wrapper (`py/moq-rs`, `swift/`, `kt/`, `go/`, `dart/`, `cpp/moq/`, `c/`) and docs together per `AGENTS.md` Cross-Package Sync.
- Run `just check` and `just test interop --all`.

Public API: breaking in `moq-ffi`, `libmoq`, and language wrappers (`phase = "api"`; mark `!` with migration notes). Wire: none.

## Waiting

- Maintainer: open `version.json` `phase = "api"` (verify `version.json` reports `"phase": "api"`).

## Required

- [Single-session moq-net](/quest/m3/kixel-net/single-session.md) - defines the `moq-net` single-session API wrapped here
