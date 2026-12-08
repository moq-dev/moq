# [L] Fair share across broadcasts and tenants on cluster links

## Goal

On a shared relay-to-relay session, broadcasts or tenants share the link fairly and priority orders streams only inside each fair domain, so one tenant's viewers asking for the highest priority never starve another tenant's broadcast. Opening more subscriptions or broadcasts never buys a tenant more than its fair bucket once tenant keying lands. Single-tenant deployments and the first and last mile keep strict priority across the session.

## Plan

Needs a fresh `/quest-plan` before starting: there is no settled design. Parked in `m5` (decided 2026-11-07, maintainer): no tenant identity exists in `moq-auth` yet (`rs/moq-auth/src/grant.rs` carries only stats `tier`/`label`), and the scheduler trait change stays cheap after the cut.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ keep parked in `m5` behind `## Waiting`, strip stale `moq-lite` `FETCH` open questions (since `lite-07` deleted wire `FETCH`; only legacy `lite-01..06` and IETF carry `FETCH`), flag the cluster-link tenant keying contradiction explicitly (per-tenant fairness on a shared relay-to-relay link requires either a path-prefix convention or wire metadata, contradicting the old "no carrier is needed on the wire" claim), and split independent receive-stream re-ranking out into [receive-stream-rerank](/quest/0.24.0/receive-stream-rerank.md).

Background and open design questions for the future `/quest-plan` session (once auth carries tenant identity):
- **Send and receive domain tiers:** `kuic` currently schedules strictly via `SendGroup` with DRR only on ties (`rs/kuic/src/connection/streams/schedule.rs`, `rs/moq-net/src/priority.rs`); restoring send domains (deleted in [moq-dev/moq#6809](https://github.com/moq-dev/moq/pull/6809)) adds a domain parameter to `transport::poll::Session::send_group` (a trait break) and mirrors onto receive-window eviction (fair domain share ahead of intra-domain priority).
- **Tenant keying across shared cluster links:** settle whether tenant identity on a relay-to-relay session comes from a configured path-prefix convention (zero wire change) or from explicit wire metadata on announcements/routes.
- **Downstream priority forwarding:** under a fair schedule, stop forwarding downstream max subscriber priority upstream across tenants (or scope it within the fair domain).
- **Protocol and transport boundaries:** settle behavior for IETF `moq-transport` (including IETF `FETCH` streams, which have no subscription), legacy `lite-01..06` `FETCH`, and transports without send domains (degrade to strict vs refuse, plus a cheap capability check).
- Prove with two broadcasts/tenants on one cluster session over a bufferbloated link: neither starves on send or stuck receive window, a downstream priority `127` never starves another domain, and fairness-off preserves strict order.

Public API: breaking `transport::poll::Session` domain seam plus additive `moq-relay` `cluster.fair` config (TBD in `/quest-plan`). Wire: TBD (none if path-prefix keyed, or tenant metadata if wire-keyed).

## Waiting

- Maintainer (action): once `moq-auth` carries tenant identity, run a fresh `/quest-plan` session to settle tenant keying across cluster links (path-prefix vs wire metadata), send/receive domain traits, and IETF/fallback behavior before implementation starts (verify: Plan records the settled design and this wait is deleted).

## Related

- [Re-rank receive streams on SUBSCRIBE_UPDATE](/quest/0.24.0/receive-stream-rerank.md) - independent receive-stream re-ranking split out of this quest
- [One parked group per subscription](https://github.com/moq-dev/moq/pull/6140) - parked groups must still yield the next stream by fair domain
