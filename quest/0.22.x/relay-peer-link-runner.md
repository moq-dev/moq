# [M] Transport-agnostic reconnect and GOAWAY runner for embedder peer links

## Goal

Provide `PeerLink::run(self, config, dial)` in `moq-relay` backed by `moq_net::Reconnect` so embedders dialing peer links over custom (including non-URL) transports get backoff redialing, peer GOAWAY handover, and automatic relay-shutdown draining without deadlocking `Relay::run`, without replacing `moq-relay`'s own `moq-tokio` peer loop or adding transport dependencies.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11110](https://github.com/moq-dev/moq/issues/11110) (follow-up to [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666)). Placed in `0.22.x-later` as a Wave 2 additive embedder API.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11110](https://github.com/moq-dev/moq/issues/11110)):
- ✅ Expose as `PeerLink::run(self, config, dial)` where `PeerLink` observes the cluster's shutdown signal internally (stopping redials and draining on relay shutdown automatically), `dial` returns an already-driven `moq_net::Session`, and `moq_net::Reconnect`'s `Target` is generalized so non-URL transports (such as peer public-key links) work without fake URLs (rejected: a standalone runner requiring callers to pass a separate stop channel and synthetic URLs).

Implementation guidance:
- Generalize `moq_net::Reconnect`'s `Target` requirement (`rs/moq-net/src/reconnect.rs:218-225`) additively (for example making redirect/URL optional on `Target` or providing a non-URL target trait/method) while keeping existing `moq-tokio` URL-based reconnect and TLA+/kla reconnect verification intact.
- Wire `PeerLink` in `moq-relay` to observe cluster shutdown internally and drive `moq_net::Reconnect`: on peer GOAWAY (`Session::draining`), dial a replacement session and drain the predecessor; on cluster shutdown, stop redialing, run `PeerLink::drain` on the live session (and any draining predecessor), and drop `PeerLink` cleanly when no session is live so `Relay::run` never hangs.
- Coordinate with [moq-dev/moq#10777](https://github.com/moq-dev/moq/pull/10777) (`Reconnect::predecessor()`) and `quest/m3/embedder-slots/drain-exempt.md` (two-phase shutdown in `#11125`) if either has landed.
- Add unit/integration tests using an in-memory/duplex transport covering backoff reconnect, peer GOAWAY handover, shutdown while connected, and shutdown while disconnected/redialing.

Public API: additive `PeerLink::run` in `moq-relay` and additive non-URL target support in `moq-net::Reconnect` (verify `just api-diff --deny` passes in `phase = "additive"`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666) (`feat/relay-embedding`) merges to `main`. Check with `gh pr view 10666 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11110](https://github.com/moq-dev/moq/issues/11110)
