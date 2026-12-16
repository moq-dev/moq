# [L] Route MoQ requests over selected sessions without mesh gossip

## Goal

A relay embedder can choose a local broadcast or upstream session per request using manual, regional, or directory-backed routing. Keep caching, fan-out and uninterrupted same-identity failover without requiring announcements or mesh gossip. The existing Kixel route table remains the default for mesh users. No wire changes.

## Plan

The [maintainer decision](https://github.com/moq-dev/moq/pull/11130#issuecomment-7644902811) split routing from direct consumption, reversing the 2026-12-06 plan to ship both together.

1. Prototype a default route that a session installs on the existing route table. Use the [two-upstream failover test](https://github.com/moq-dev/moq/blob/89a6fd694c5a3f7af8372c11f6fe4b14a0596799/rs/moq-net/tests/integration/pluggable_routing.rs#L435-L573) as the target. Two viewers share one upstream subscription and keep reading across a switch within one identity through the existing front and resume logic.
2. Close four gaps in the claim and request path.
   - Serve an unlisted claim on a table miss without advertising it or masking explicit routes.
   - Ask the resolver again when its selected source closes while demand remains.
   - Carry requester context on `Request` so forwarding respects identity and node pins, excludes the ingress peer, and lets an embedder resolving an unlisted local broadcast alias on a table miss authorize the mapped source path against the viewer's current live subscribe grant (decided 2026-12-14, maintainer, `/quest-import` of [#11954](https://github.com/moq-dev/moq/issues/11954): ✅ fold server-side miss source-grant auth into this quest + paired `@moq/watch` direct-unlisted quest; rejected: two separate quests without folding). Keep the alias-to-source mapping application-defined, preserve explicit route precedence, advertised grants, and publish permissions, honor live grant narrowing/revocation (including on cached alias answers, stopping the narrowed viewer while another permitted viewer sharing the alias keeps reading), keep resolved aliases out of mesh announcements and discovery (including hidden-path listings), mint a fresh identity when an alias selects a replacement recording so existing pinned readers stay on their selection, and bill egress against the requested alias path.
   - Give a session with no attached origin a private origin for its default route. Its driver must end with the session.
3. Exercise direct consumption through the private default route. Retire the separate `session::Direct` path if the table preserves sharing, authorization and session teardown without discovery.
4. Expose the resolver to `moq-net` and relay embedders for subscriptions, fetches, listings and datagrams. Keep proxy forwarding independent of the resolver and keep the dependency from `moq-net` to `kixel-net`. If the table cannot support these semantics, use the [poll-based Router trait](https://github.com/moq-dev/moq/blob/89a6fd694c5a3f7af8372c11f6fe4b14a0596799/rs/moq-net/src/routing.rs) from the earlier head as the fallback.
5. Exercise refusals, route changes, requester exclusion, local-only views, unlisted-alias source-grant authorization (two viewers sharing one alias with differing grants, live narrowing/revocation on cached answers, replacement recording identity separation, non-listing including hidden listings, and requested-path egress billing), and ordinary forwarding alongside custom routes. Benchmark fan-out across upstream and viewer counts. Run `just check` and `just test interop --all`.

## Related

- [Kixel network split](/quest/0.23/kixel-net/README.md)
- [Play known unlisted broadcasts directly in @moq/watch](/quest/0.22.x/watch-direct-unlisted.md) - paired `@moq/watch` direct unlisted playback mode closing [#11954](https://github.com/moq-dev/moq/issues/11954)
- [#11954](https://github.com/moq-dev/moq/issues/11954) - server-side unlisted local broadcast source-grant resolution folded here
