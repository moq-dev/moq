# [M] Event-driven viewer bitrate tracking for moq --listen encoders

## Goal

`moq-cli --listen` encoders follow active viewers cleanly without an idle or unrelated slow viewer capping faster viewers on other tracks, and without adding `moq_net::bandwidth::{Lowest, Member}` or a 1-second polling timer (and delete the temporary `Session::poll_idle_changed` shim).

Non-goals: polling loops/timers (per `AGENTS.md`), adding `moq_net::bandwidth::{Lowest, Member}` (dropped during `#12876`), or mirroring in retiring hand-written `js/net`.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#12876](https://github.com/moq-dev/moq/pull/12876)): ✅ drop the additive `moq_net::bandwidth::{Lowest, Member}` API (already dropped on `#12876`) and reject `#12876`'s 1-second byte-count polling timer (which had audio-only and ACK false positives); solve via event-driven MoQ demand in `0.23` alongside [feedback-bitrate-adaptation](/quest/0.23/feedback-bitrate-adaptation.md), and delete the temporary `Session::poll_idle_changed` shim (`rs/moq-net/src/session.rs`).

Public API: none (or unified with `0.23` bitrate adaptation). Wire: none.

## Closes

- [#12781](https://github.com/moq-dev/moq/issues/12781)

## Related

- [Adapt publisher encoder bitrate from LISTEN/PUBLISH feedback](/quest/0.23/feedback-bitrate-adaptation.md) - complementary publisher bitrate adaptation through relays via `LISTEN`/`PUBLISH` feedback tracks
