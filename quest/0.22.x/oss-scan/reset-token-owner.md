# [M] Answer only for connection IDs an endpoint owns now

## Goal

An endpoint sends a stateless reset only for an ID that no other live endpoint owns, during a handoff and behind a QUIC-LB balancer.

## Plan

From the 2026-12-15 security scan (ANT-2026-PCK5NUMT, I5TL3GQF, 4KR5UH56). Handoffs hit the first without an attacker: the report measured one reset in 12 upgrades.

Decided 2026-12-22 (maintainer): ✅ fix the behavior now through an additive kuic setter, and fold it into the new trait in [cid-generator](/quest/m3/embedder-slots/cid-generator.md) (rejected: removing `set_generations` now, which is breaking; leaving it until m3).

- `Shard::owns` (`rs/kuic/src/cid_generator.rs`) accepts both generations for the socket's whole life. Accept the other generation's IDs only while this process steers alone, which `rs/moq-relay/src/handoff.rs` knows. The predecessor must learn when it hands over.
- `ServerIdGenerator` (`rs/moq-tokio/src/quic/driver/forward.rs`) gets a `validate` that accepts only its own length, length byte, and server ID.
- Those two also cover a short header behind a leading 0-RTT packet; test it.

Public API: an additive setter on `RandomConnectionIdGenerator`. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-PCK5NUMT.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-I5TL3GQF.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-4KR5UH56.
```
