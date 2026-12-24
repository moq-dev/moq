# [M] Answer only for connection IDs an endpoint owns now

## Goal

An endpoint sends a stateless reset only for an ID that no other live endpoint owns, during a handoff and behind a QUIC-LB balancer.

## Plan

From the 2026-12-15 security scan (ANT-2026-PCK5NUMT, I5TL3GQF, 4KR5UH56). Handoffs hit the first without an attacker: the report measured one reset in 12 upgrades.

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ move this to `0.23` rather than adding a throwaway additive setter on `RandomConnectionIdGenerator` during `0.22.x`. Design the handoff ownership state directly on `RandomConnectionIdGenerator` / `Shard` (and coordinate with [cid-generator](/quest/m3/embedder-slots/cid-generator.md) once `resplit-milestones` moves it into `0.23`).

- `Shard::owns` (`rs/kuic/src/cid_generator.rs`) accepts both generations for the socket's whole life. Accept the other generation's IDs only while this process steers alone, which `rs/moq-relay/src/handoff.rs` knows, by carrying a shared ownership state (e.g. an atomic/handle passed at generator construction, rather than an additive post-hoc setter) so the predecessor stops validating handed-over IDs when it hands over.
- `ServerIdGenerator` (`rs/moq-tokio/src/quic/driver/forward.rs`) gets a `validate` that accepts only its own length, length byte, and server ID.
- Those two also cover a short header behind a leading 0-RTT packet; test it.

Public API: breaking `RandomConnectionIdGenerator` / `Shard` handoff ownership parameter in `0.23` (aligned with `CidGenerator::validate`). Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-PCK5NUMT.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-I5TL3GQF.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-4KR5UH56.
```
