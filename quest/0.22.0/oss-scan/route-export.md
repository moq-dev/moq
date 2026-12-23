# [L] Resolve route exports once per change

## Goal

Announcing, updating, or asking costs work proportional to what the asker is newly told, not to its prefixes times the claims above them, and no single request holds the origin lock for all of it.

## Plan

From the 2026-12-15 security scan (ANT-2026-2XOZ7SLH, O5RUA5DU), in `rs/kixel-net/src/route/{relay,node}.rs`:

- Resolve a claim covering several of one peer's prefixes once per (peer, identity), and share the result.
- Drain the initial set at the reader's pace instead of in one lock hold, and charge what is stored to the asker's announce budget. Disconnecting must not repeat the walk per prefix.
- Mark a broadcast dirty only when its chosen claim or what it exports changed, a new epoch from the same source included, and coalesce refreshes per flush.

Sweep the benchmark over prefixes per peer and claims. Land after [route-copies](/quest/0.22.0/oss-scan/route-copies.md) if both are open, since they share a file. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-2XOZ7SLH.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-O5RUA5DU.
```

## Related

- [Route wakes](/quest/m3/route-wakes.md)
