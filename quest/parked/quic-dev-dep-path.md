# [XS] Internal dev-dependencies use a path

## Goal

Internal dev-dependencies use a path instead of `workspace = true`, so `cargo publish` strips them rather than pinning an unpublished version.

## Plan

Widened 2026-10-31 from [moq-dev/moq#7260](https://github.com/moq-dev/moq/pull/7260). External dev-dependencies already take the workspace version (`sh/rs/arch.py` enforces it since [moq-dev/moq#10994](https://github.com/moq-dev/moq/pull/10994)); what remains is internal crates taken with `workspace = true` in `[dev-dependencies]` tables, such as `kio` in `rs/moq-audio`, `rs/moq-e2ee`, `rs/moq-ffi`, `rs/moq-mux`, `rs/moq-srt`, and `rs/moq-transcode` (`cargo metadata`, or grep the `[dev-dependencies]` tables).

Moved to m5 2026-11-12 (maintainer, /quest-audit): no consumer; parked rather than deleted.

Public API: none. Wire: none.
