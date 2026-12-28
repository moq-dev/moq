# [M] Event-driven viewer bitrate tracking for moq --listen encoders

## Goal

`moq-cli --listen` encoders follow active viewers cleanly without an idle or unrelated slow viewer capping faster viewers on other tracks, and without adding `moq_net::bandwidth::{Lowest, Member}` or a 1-second polling timer (and delete the temporary `Session::poll_idle_changed` shim).

Non-goals: polling loops/timers (per `AGENTS.md`), adding `moq_net::bandwidth::{Lowest, Member}` (dropped during `#12876`).

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#12876](https://github.com/moq-dev/moq/pull/12876)): ✅ drop the additive `moq_net::bandwidth::{Lowest, Member}` API (already dropped on `#12876`) and reject `#12876`'s 1-second byte-count polling timer (which had audio-only and ACK false positives); solve via event-driven MoQ demand in `0.23` alongside [feedback-bitrate-adaptation](/quest/0.23.x/feedback-bitrate-adaptation.md), and delete the temporary `Session::poll_idle_changed` shim (`rs/moq-net/src/session.rs`).

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/` and keep `js/net` hand-written until a measured `rattle2` replacement exists (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports). `moq-cli --listen` and deleting Rust-only `Session::poll_idle_changed` have no JS counterpart, but any new `moq-net` public API introduced to solve this must be mirrored in `js/net` per `AGENTS.md` Cross-Package Sync.

Public API: none (or unified with `0.23` bitrate adaptation across `moq-net` and `js/net`). Wire: none.

## Closes

- [#12781](https://github.com/moq-dev/moq/issues/12781)

## Related

- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23.x/feedback-bitrate-adaptation.md) - complementary publisher bitrate adaptation through relays via `LISTEN`/`PUBLISH` feedback tracks
