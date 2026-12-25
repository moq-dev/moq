# [M] Let native SDK history handlers report temporary group read refusals

## Goal

`MoqFill` (`rs/moq-ffi/src/producer.rs`) and every retained generated/hand-written language wrapper (C, C++, Go, Python, Kotlin, Swift) expose `refuse_groups` and `max_delay` (matching Rust `FillGroups::refuse_groups` and `FillGroups::max_delay`) so history and on-demand fill handlers can inspect readers' widest live max delay and report temporary refusals or reject stale groups without permanently dropping them.

Non-goals: breaking existing `accept` / `drop_groups` signatures or wire formats; adding them to [`libmoq`](/quest/0.24/c-retire.md), whose final line is 0.22.

## Plan

Tracked in [moq-dev/moq#10226](https://github.com/moq-dev/moq/issues/10226) (with `MoqFill::max_delay` folded from [moq-dev/moq#13738](https://github.com/moq-dev/moq/issues/13738) because a handler needs `refuse_groups` to act on `max_delay` without permanently dropping groups).

Rust `FillGroups::refuse_groups` (`rs/moq-net/src/model/track/fill.rs`) already exists (and `FillGroups::max_delay` is added by [fill-groups-max-delay](/quest/0.22.x/fill-groups-max-delay.md)), while `MoqFill` (`rs/moq-ffi/src/producer.rs`) exposes only `accept` and `drop_groups` (and dropping an unanswered fill permanently drops owed groups). Requires [ffi-exporter](/quest/0.23/ffi-exporter.md) so wrappers are updated once on the `rust2` exporter rather than twice.

Steps:
- Expose `refuse_groups` on `MoqFill` in `rs/moq-ffi` (accepting a typed stream error / `MoqStreamError` consistent with `moq-ffi`'s error conventions) and `max_delay` (returning an optional duration / `None` for history or unlimited live readers, matching `FillGroups::max_delay`).
- Update every retained binding wrapper (C, C++, Go, Python, Kotlin, Swift) and docs together per `AGENTS.md` Cross-Package Sync.
- Add tests in Rust and wrappers verifying that refusing a fill leaves groups retryable rather than permanently dropped and that `max_delay` reports readers' widest live max delay (widening to `None` when a history reader joins), and run `just test interop --all`.

Public API: additive `refuse_groups` and `max_delay` methods on `MoqFill` and all language wrappers. Wire: none.

## Required

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - avoids double-updating all language wrappers

## Closes

- [#10226](https://github.com/moq-dev/moq/issues/10226)

## Related

- [Expose FillGroups max delay for on-demand fill handlers](/quest/0.22.x/fill-groups-max-delay.md) - exposes `FillGroups::max_delay` in Rust and JS; FFI support is folded here because `MoqFill` cannot refuse groups yet
