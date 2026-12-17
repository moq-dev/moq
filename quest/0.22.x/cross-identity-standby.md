# [L] Cross-identity metadata standby failover for silent independent publishers at one path

## Goal

Extend `moq-net`'s opt-in metadata standby (`origin::Config::standby` / `moq` and `moq-relay` `--cluster-standby`) across independent publisher identities announcing the same path: on any origin that opts in to standby, when the winning identity stops delivering frames for longer than its readers' delay budget while another identity at the same path is actively advancing tracks, demote the silent identity in that origin so its `origin::Consumer::follow` (and downstream consumers such as `moq --cluster-standby export ts --stitch --follow`) switch cleanly to the live identity.

Non-goals: switching on raw silence when no other identity at that path is advancing (preserving "evidence is comparison, never silence"), turning standbys on by default inside CDN tiers, modifying `lite-07` claim forwarding to suppress or re-cost identities for downstream clients that did not opt in, or resuming a stream seamlessly across distinct publisher identities (independent identities remain distinct broadcasts).

## Plan

Decided 2026-12-11 (maintainer, `/quest-import` of external report [#11261](https://github.com/moq-dev/moq/issues/11261)): ✅ extend the opt-in metadata-subscription standby pattern from [route-health](/quest/0.22.x/route-health/README.md) across independent publisher identities at the same path in `moq-net` / `origin::follow` (rejected: media-layer stall detection in `moq-mux`'s `ts::Follower` + importer idle timeout only; closing and requiring separate paths).

Context from [#11261](https://github.com/moq-dev/moq/issues/11261) and `quest/0.22.x/route-health/README.md`:
- Same-identity standby failover (`rs/moq-net/src/model/standby.rs`, shipped in [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)) compares a metadata-only subscription on an alternate route to the *same* `Identity`, comparing exact group/frame numbers.
- When two independent publishers (different `Identity`s) announce the same path and the winning publisher's upstream stalls (e.g., `SIGSTOP` on `tsp` feeding `moq import ts`) while its QUIC session stays live, `--cluster-standby` only probes alternate routes to the same silent identity and followers sit dark indefinitely.

Design (preserving `route-health` principles):
- **Opt-in and where demotion runs:**
  - Rides on `origin::Config::standby` (exposed via `--cluster-standby` / `cluster.standby` on both `moq-relay` and `moq-cli`, which already flattens `moq_relay::cluster::Config` at `rs/moq-cli/src/args.rs:531` into `origin_config.standby` at `rs/moq-relay/src/cluster.rs:1918`), remaining off by default with zero breaking API changes in `0.22.x`. Verify `--cluster-standby` also propagates to the origin when `moq` connects via plain `--connect` (not only `--cluster-connect`).
  - Demotion is local to the opted-in origin, matching same-identity `route-health` (no wire change):
    - On a `lite-07` follower that opts in (such as `moq --cluster-connect ... --cluster-standby export ts --stitch --follow`, the exact setup in [#11261](https://github.com/moq-dev/moq/issues/11261), or any Rust/JS client setting `origin::Config::standby = true`), the follower's own origin sees both `(path, identity)` claims, runs the metadata probe on the alternate identity, and demotes the silent identity locally so `origin::Consumer::follow` switches directly to the live identity.
    - On a `lite-07` relay with `--cluster-standby`, relay-local demotion switches the relay's own local consumers and legacy single-winner (`lite-06` / `moq-transport`) downstream clients; the relay continues forwarding every `(path, identity)` claim unchanged to downstream `lite-07` peers so pinned readers and non-standby clients are unaffected. Downstream `lite-07` followers that want silent-publisher switching opt in themselves via `origin::Config::standby` / `--cluster-standby`.
- **Evidence is comparison, never silence:** When `standby` is enabled and another `Identity` announces the same path while the winning identity has demanded payload tracks:
  - Probe the next-best alternate `Identity` at that path using a metadata-only subscription (only for payload demand, matching same-identity standby's no-branching rule, and mirroring how `route-health` monitors tracks without fetching media payloads).
  - Unlike same-identity standby (which compares matching group/frame IDs), cross-identity publishers have independent group/timestamp spaces. Evidence of stall is **activity comparison**: the active identity delivers zero progress across its demanded track(s) for longer than the reader's max delay budget (or 2 s default when unbounded, matching `route-health`) while the alternate identity's metadata subscription is actively advancing new groups/frames over that same window.
  - When neither identity shows progress (both quiet or paused), nothing demotes and the standby rotates to any remaining alternate identity with doubled patience, matching `standby.rs`.
- **Demotion and recovery:**
  - Once an active identity is proven silent against an advancing alternate identity, demote that identity for the path in this origin so `origin::Consumer::follow` (and new requests) switch to the live alternate identity as a normal replacement broadcast (`RouteKind::Restart` / `follow` handoff).
  - A demoted identity does not take the path back while the working identity continues advancing (matching `route-health`'s no-flap rule), and recovers if the working identity ends or itself goes silent while the demoted one resumes advancing, or when the demoted identity retracts and re-announces.
  - Keep same-identity route failover strictly ahead of cross-identity demotion: if the active identity has another healthy route of its *own*, same-identity standby recovers it without switching broadcasts.
- **Cross-package sync and docs:** Mirror the behavior in `js/net` alongside `rs/moq-net` (per `AGENTS.md` Cross-Package Sync, matching [moq-dev/moq#10968](https://github.com/moq-dev/moq/pull/10968)), update `quest/0.22.x/route-health/README.md` to record that `origin::Config::standby` / `--cluster-standby` now also covers cross-identity silent-publisher failover on opted-in origins, and update `doc/setup/redundancy.md` to document enabling `--cluster-standby` on the follower for silent-publisher failover. Cover single-relay, multi-hop cluster, and `moq --cluster-standby export ts --stitch --follow` end-to-end scenarios (including paused-clock tests for: silent active + live backup switches, both quiet stays put, active with healthy alternate route of same identity prefers same-identity failover, demoted publisher does not flap back while backup delivers).

Public API: none (reuses existing `origin::Config::standby` and `--cluster-standby` opt-in). Wire: none (uses existing `lite-07` metadata subscriptions; `lite-07` claim forwarding stays unchanged).

## Closes

- [#11261](https://github.com/moq-dev/moq/issues/11261)

## Related

- [Route health](/quest/0.22.x/route-health/README.md) - same-identity metadata standby failover that this extends across independent identities at one path
- [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) - Rust same-identity standby implementation
- [moq-dev/moq#10968](https://github.com/moq-dev/moq/pull/10968) - JS `@moq/net` same-identity standby implementation
