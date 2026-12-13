# [L] Route MoQ requests over selected sessions without mesh gossip

## Goal

A relay embedder can choose a local broadcast or upstream session per request using manual, regional, or directory-backed routing. Keep caching, fan-out and uninterrupted same-identity failover without requiring announcements or mesh gossip. The existing Kixel route table remains the default for mesh users. No wire changes.

## Plan

The [maintainer decision](https://github.com/moq-dev/moq/pull/11130#issuecomment-7644902811) split routing from direct consumption, reversing the 2026-12-06 plan to ship both together.

1. Prototype a default route that a session installs on the existing route table. Use the [two-upstream failover test](https://github.com/moq-dev/moq/blob/89a6fd694c5a3f7af8372c11f6fe4b14a0596799/rs/moq-net/tests/integration/pluggable_routing.rs#L435-L573) as the target. Two viewers share one upstream subscription and keep reading across a switch within one identity through the existing front and resume logic.
2. Close four gaps in the claim and request path.
   - Start with a local unlisted answer on a table miss as an independently testable change. Check both existing and new discovery cursors, a broader explicit claim, refusal by that claim, and an explicit route arriving while the answer is pending.
   - Ask the resolver again when its selected source closes while demand remains.
   - Carry requester context on `Request` so forwarding respects identity and node pins and excludes the ingress peer. Check node pins at `poll_node_filter`, before lookup. Exercise an ingress peer and a local-only reader both before and after another viewer populates the cache. Compatible viewers must still share one subscription.
   - Give a session with no attached origin a private origin for its default route. Its driver must end with the session.
3. Exercise direct consumption through the private default route. Retire the separate `session::Direct` path if the table preserves sharing, authorization and session teardown without discovery.
4. Expose the resolver to `moq-net` and relay embedders for subscriptions, fetches, listings and datagrams. Keep proxy forwarding independent of the resolver and keep the dependency from `moq-net` to `kixel-net`. If the table cannot support these semantics, use the [poll-based Router trait](https://github.com/moq-dev/moq/blob/89a6fd694c5a3f7af8372c11f6fe4b14a0596799/rs/moq-net/src/routing.rs) from the earlier head as the fallback.
5. Exercise refusals, route changes, requester exclusion, local-only views, and ordinary forwarding alongside custom routes. Test a switch while the first source is still open separately from source loss, and never splice a different identity. Check `TRACKS` beneath the fallback prefix while preserving the ordinary covering claim's listing behavior. Mirror public origin API changes in Rust and JS. Benchmark fan-out across upstream and viewer counts. Run `just check` and `just test interop --all`.

## Related

- [Kixel network split](/quest/m3/kixel-net/README.md)
