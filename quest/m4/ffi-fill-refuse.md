# [M] Let native SDK history handlers report temporary group read refusals

## Goal

`MoqFill` (`rs/moq-ffi/src/producer.rs`), `rs/libmoq`, and every generated/hand-written language wrapper (C, C++, Go, Python, Kotlin, Swift, Dart) expose `refuse_groups` (matching Rust `FillGroups::refuse_groups`) so history backends can report transient storage failures without permanently dropping groups.

Non-goals: breaking existing `accept` / `drop_groups` signatures or wire formats.

## Plan

Tracked in [moq-dev/moq#10226](https://github.com/moq-dev/moq/issues/10226).

Rust `FillGroups::refuse_groups` (`rs/moq-net/src/model/track/fill.rs`) already exists, while `MoqFill` (`rs/moq-ffi/src/producer.rs`) exposes only `accept` and `drop_groups` (and dropping an unanswered fill permanently drops owed groups). Requires [ffi-exporter](/quest/m3/ffi-exporter/switch-bindings.md) so wrappers are updated once on the `rust2` exporter rather than twice.

Steps:
- Expose `refuse_groups` on `MoqFill` in `rs/moq-ffi` (accepting a typed stream error / `MoqStreamError` consistent with `moq-ffi`'s error conventions) and `rs/libmoq`.
- Update every binding wrapper (C, C++, Go, Python, Kotlin, Swift, Dart) and docs together per `AGENTS.md` Cross-Package Sync.
- Add tests in Rust and wrappers verifying that refusing a fill leaves groups retryable rather than permanently dropped, and run `just test interop --all`.

Public API: additive `refuse_groups` method on `MoqFill` / `libmoq` and all language wrappers. Wire: none.

## Required

- [Switch moq's bindings to rust2's exporter](/quest/m3/ffi-exporter/switch-bindings.md) - avoids double-updating all language wrappers

## Related

- [Archive time followups](/quest/m5/archive-time-followups.md) - also extends `MoqFill` (`floor`) across bindings

## Closes

- [#10226](https://github.com/moq-dev/moq/issues/10226)
