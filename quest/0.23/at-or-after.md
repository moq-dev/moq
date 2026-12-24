# [M] Monotonic group timestamp helper without a TOCTOU pre-flight call

## Goal

Give callers that write timed tracks or JSON snapshots/windows a clean, atomic way to guarantee monotonic group timestamps without exposing a non-atomic `at_or_after` pre-flight helper across 7 languages.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ revert [moq-dev/moq#13097](https://github.com/moq-dev/moq/pull/13097) (`Track::Producer::at_or_after` and `Json.{Snapshot,Window}::at_or_after`) from `0.22.x` (tracked in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279)) rather than baking a non-atomic TOCTOU pre-flight helper into 7 language bindings, and design the clean monotonic timestamp API for `0.23`.

- Replace the pre-flight read-then-append pattern with an atomic append/allocation or timescale-level monotonic clock API across Rust, JS, and `moq-ffi` bindings.

Public API: breaking or redesigned additive in `0.23`. Wire: none.
