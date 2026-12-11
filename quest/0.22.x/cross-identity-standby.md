# [L] Cross-identity metadata standby failover for silent independent publishers at one path

## Goal

Extend `moq-net`'s opt-in metadata standby (`origin::Config::standby` / `moq-relay` `--cluster-standby`) across independent publisher identities announcing the same path: when the winning identity stops delivering frames for longer than its readers' delay budget while another identity at the same path is actively advancing tracks, demote the silent identity so followers (`origin::Consumer::follow` and downstream consumers such as `moq export ts --stitch --follow`) switch cleanly to the live identity.

Non-goals: switching on raw silence when no other identity at that path is advancing (preserving "evidence is comparison, never silence"), turning standbys on by default inside CDN tiers, or resuming a stream seamlessly across distinct publisher identities (independent identities remain distinct broadcasts).

## Plan

Decided 2026-12-11 (maintainer, `/quest-import` of external report [#11261](https://github.com/moq-dev/moq/issues/11261)): ✅ extend the opt-in metadata-subscription standby pattern from [route-health](/quest/m3/route-health/README.md) across independent publisher identities at the same path in `moq-net` / `origin::follow` (rejected: media-layer stall detection in `moq-mux`'s `ts::Follower` + importer idle timeout only; closing and requiring separate paths).

Context from [#11261](https://github.com/moq-dev/moq/issues/11261) and `quest/m3/route-health/README.md`:
- Same-identity standby failover (`rs/moq-net/src/model/standby.rs`, shipped in [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)) compares a metadata-only subscription on an alternate route to the *same* `Identity`, comparing exact group/frame numbers.
- When two independent publishers (different `Identity`s) announce the same path and the winning publisher's upstream stalls (e.g., `SIGSTOP` on `tsp` feeding `moq import ts`) while its QUIC session stays live, `--cluster-standby` only probes alternate routes to the same silent identity and followers sit dark indefinitely.

Design (preserving `route-health` principles):
- **Opt-in scope:** Rides on `origin::Config::standby` (and `moq-relay`'s `--cluster-standby` / `cluster.standby`), remaining off by default with zero breaking API changes in `0.22.x`.
- **Evidence is comparison, never silence:** When `standby` is enabled and another `Identity` announces the same path while the winning identity has demanded payload tracks:
  - Probe the next-best alternate `Identity` at that path using a metadata-only subscription (only for payload demand, matching same-identity standby's no-branching rule, and mirroring how `route-health` monitors tracks without fetching media payloads).
  - Unlike same-identity standby (which compares matching group/frame IDs), cross-identity publishers have independent group/timestamp spaces. Evidence of stall is **activity comparison**: the active identity delivers zero progress across its demanded track(s) for longer than the reader's max delay budget (or 2 s default when unbounded, matching `route-health`) while the alternate identity's metadata subscription is actively advancing new groups/frames over that same window.
  - When neither identity shows progress (both quiet or paused), nothing demotes and the standby rotates to any remaining alternate identity with doubled patience, matching `standby.rs`.
- **Demotion and recovery:**
  - Once an active identity is proven silent against an advancing alternate identity, demote that identity for the path so `origin::Consumer::follow` (and new requests) switch to the live alternate identity as a normal replacement broadcast (`RouteKind::Restart` / `follow` handoff).
  - A demoted identity does not take the path back while the working identity continues advancing (matching `route-health`'s no-flap rule), and recovers if the working identity ends or itself goes silent while the demoted one resumes advancing, or when the demoted identity retracts and re-announces.
  - Keep same-identity route failover strictly ahead of cross-identity demotion: if the active identity has another healthy route of its *own*, same-identity standby recovers it without switching broadcasts.
- **Cross-package sync:** Mirror the behavior in `js/net` alongside `rs/moq-net` (per `AGENTS.md` Cross-Package Sync, matching [moq-dev/moq#10968](https://github.com/moq-dev/moq/pull/10968)), update `doc/setup/redundancy.md` to document silent-publisher failover under `--cluster-standby`, and cover single-relay, multi-hop cluster, and `moq export ts --stitch --follow` end-to-end scenarios (including paused-clock tests for: silent active + live backup switches, both quiet stays put, active with healthy alternate route of same identity prefers same-identity failover, demoted publisher does not flap back while backup delivers).

Public API: none (reuses existing `origin::Config::standby` and `--cluster-standby` opt-in). Wire: none (uses existing `lite-07` metadata subscriptions).

## Closes

- [#11261](https://github.com/moq-dev/moq/issues/11261)

## Related

- [Route health](/quest/m3/route-health/README.md) - same-identity metadata standby failover that this extends across independent identities at one path
- [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) - Rust same-identity standby implementation
- [moq-dev/moq#10968](https://github.com/moq-dev/moq/pull/10968) - JS `@moq/net` same-identity standby implementation
