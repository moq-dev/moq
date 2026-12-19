# [S] Drop niche client config knobs from moq-ffi and language wrappers

## Goal

Slim `moq-ffi`'s client config surface across all language bindings (`py/`, `swift/`, `kt/`, `go/`, `cpp/`, `c/`) by dropping `MoqBackoff.max_unlimited` and `MoqClientConfig.{race, resolution_delay}` and simplifying `MoqQuicConfig.keylog` from `Option<bool>` to `bool` (default `false`).

Non-goals: removing `race` / `resolution_delay` from Rust `moq-tokio` (where CLI/relay operators use them), or patching retiring hand-written `rs/libmoq`.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Drop `MoqBackoff.max_unlimited` and `MoqClientConfig.{race, resolution_delay}`, simplify `MoqQuicConfig.keylog` to `bool = false` in `0.23`, and skip `libmoq` / UniFFI `Duration` default workarounds (rejected: keeping the niche FFI knobs; patching retiring `libmoq`).

Steps:
- `rs/moq-ffi/src/session.rs`:
  - Remove `MoqBackoff.max_unlimited` (unbounded exponential retry delay isn't useful for live media; callers set a large explicit `max` if needed).
  - Remove `MoqClientConfig.race` and `MoqClientConfig.resolution_delay` (low-level RFC 8305 Happy Eyeballs timers stay on Rust `moq-tokio`).
  - Change `MoqQuicConfig.keylog` from `#[uniffi(default = None)] Option<bool>` to `#[uniffi(default = false)] bool` (`None` and `Some(false)` were identical).
- Update all language wrappers (`py/moq-rs`, `swift/`, `kt/moq`, `go/wrapper`, `cpp/moq`, `c/moq`), tests, and docs per `AGENTS.md` Cross-Package Sync.
- Run `just test interop --all` and language checks, mark PR with `!`, and document removals under `## Impact` for `MIGRATE.md`.

Public API: breaking field removals/type change in `moq-ffi` and all SDK wrappers. Wire: none.

## Related

- [Expose video playout delay estimation in moq-ffi and auto-append C/C++ implementation tokens](/quest/0.23/ffi-video-estimate-and-c-implementation-tokens.md) - sibling 0.23 FFI parity work
- [Switch to rust2's exporter](/quest/0.23/ffi-exporter.md) - replaces UniFFI generator in 0.23
