# [M] Split moq-tokio binary scaffolding into an internal crate

## Goal

Binary and operational utilities currently exported by `moq-tokio` (`cli`, `jemalloc`, `panic`, `watch`, `secret`, `Log`, `RedactedUrl`) move out of `moq-tokio` into an internal workspace crate (such as `moq-app` or `moq-bin`), leaving `moq-tokio`'s public surface focused on Tokio transport (`Client`, `Server`, `Listener`, `Connection`, `Config`) and stopping `moq-tokio` from leaking `usage_rs` and `toml::Value` in its public API.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit): ✅ defer splitting `moq-tokio`'s binary scaffolding to `m3` (rejected: splitting in `m2` before `0.22.0`, which would churn `moq-relay`, `moq-cli`, and downstream binaries right before the cut). Smaller leak trims landed in [transport-and-kio](/quest/m2/api-audit/transport-and-kio.md).

Check downstream consumers (`kixel`, `moq.pro`, `studio`) before deciding whether the extracted crate is workspace-private or published as its own crate, then move `cli`, `jemalloc`, `panic`, `watch`, `secret`, `Log`, and `RedactedUrl` together and update `moq-relay`, `moq-cli`, and `moq-tokio`'s `MIGRATE.md`.

Public API: breaking in `moq-tokio` (lands in the next API phase after `0.22.0`). Wire: none.

## Related

- [Trim moq-tokio, moq-quic, qmux, and kio API leaks and renames](/quest/m2/api-audit/transport-and-kio.md) - smaller m2 leak trims
