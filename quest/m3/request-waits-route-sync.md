# [M] An origin request waits for covering routes to sync before a local claim answers

## Goal

`origin::Consumer::request` (`rs/moq-net/src/model/origin.rs`, with `Requesting::poll_ok`) doesn't settle on a local claim's answer until the discovery it registers (`path_routes`) has synced the peers' routes covering the path, and then it ranks local and peer routes together. Today a local claim on a covering prefix answers at once, and a refusal from it (e.g. no capacity) is final, even when a session's peer is about to report a cheaper route. `poll_ok` waits for `discovery.poll_synced()` only when the lookup came back `Unroutable`.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import`): ✅ plan a fix in moq-net, since claims and `request` are public API that any origin which both claims and peers can hit (rejected: close it as kixel.ai-specific).

Scenario (seen at `fe8bcbef93`): a host with one origin claims `pipe/u` at a high cost because it is full, another host claims `pipe/u` cheaply through a relay, and a request on the full host for `pipe/u/text/a` gets refused by its own claim.

Guidance:
- The wait is bounded by sync, which each session reports through MoQ, so add no timer. Versions that can't mark the sync boundary count as synced as `poll_synced` documents.
- Decide whether to hold every answer until sync, or only a refusal or a costlier local route, and measure the added latency of a request answered locally on a fresh session.
- Test on a paused clock: the scenario above routes to the cheap peer, and a request whose only route is local still resolves once synced.
- Once fixed, the workaround in the downstream caller (draining `scope(path).covering().with_hidden(true).routes()` until `poll_synced` before requesting) can go. Note it in the PR.

Public API: none expected (a behavior change). Wire: none.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to decide whether `origin::Consumer::request` holds every local answer until route sync, holds only a refusal or costlier local route, or answers at once and moves to a cheaper peer route once synced (which must then also say how a local refusal before sync recovers, since an immediate `Unroutable` ends the request, or keep the downstream workaround and narrow the Goal); weigh the first two against `rs/moq-net/AGENTS.md`'s "a relay never blocks on peers" rule (`poll_ok` already waits for sync on `Unroutable`), and update Goal and Guidance to the chosen rule (verify: chosen rule is recorded in Plan and this wait is deleted).

## Closes

- [#10470](https://github.com/moq-dev/moq/issues/10470)
