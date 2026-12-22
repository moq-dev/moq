# [M] Let native SDK history handlers report temporary group read refusals

## Goal

`MoqFill` (`rs/moq-ffi/src/producer.rs`) and every retained generated/hand-written language wrapper (C, C++, Go, Python, Kotlin, Swift) expose `refuse_groups` (matching Rust `FillGroups::refuse_groups`) so history backends can report transient storage failures without permanently dropping groups.

Non-goals: breaking existing `accept` / `drop_groups` signatures or wire formats; adding it to [`libmoq`](/quest/0.24/c-retire.md), whose final line is 0.22.

## Plan

Tracked in [moq-dev/moq#10226](https://github.com/moq-dev/moq/issues/10226).

Rust `FillGroups::refuse_groups` (`rs/moq-net/src/model/track/fill.rs`) already exists, while `MoqFill` (`rs/moq-ffi/src/producer.rs`) exposes only `accept` and `drop_groups` (and dropping an unanswered fill permanently drops owed groups). Requires [ffi-exporter](/quest/0.23/ffi-exporter.md) so wrappers are updated once on the `rust2` exporter rather than twice.

Steps:
- Expose `refuse_groups` on `MoqFill` in `rs/moq-ffi` (accepting a typed stream error / `MoqStreamError` consistent with `moq-ffi`'s error conventions).
- Update every retained binding wrapper (C, C++, Go, Python, Kotlin, Swift) and docs together per `AGENTS.md` Cross-Package Sync.
- Add tests in Rust and wrappers verifying that refusing a fill leaves groups retryable rather than permanently dropped, and run `just test interop --all`.

Public API: additive `refuse_groups` method on `MoqFill` and all language wrappers. Wire: none.

## Required

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - avoids double-updating all language wrappers

## Closes

- [#10226](https://github.com/moq-dev/moq/issues/10226)
