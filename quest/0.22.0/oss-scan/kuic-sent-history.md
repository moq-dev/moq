# [M] Bound kuic's sent and lost packet history

## Goal

A connection's sent and lost packet records stay proportional to what the congestion window let out, whatever the path or the peer does.

## Plan

From the 2026-12-15 security scan (ANT-2026-1UCA9JRV, G8NK6NAT, WUPCJQY2). The fix plan is in private advisory [GHSA-fr6r-hfvw-x8cv](https://github.com/moq-dev/moq/security/advisories/GHSA-fr6r-hfvw-x8cv). Keep its details out of the PR, commits, and test comments until it publishes.

[#10960](https://github.com/moq-dev/moq/issues/10960) reworks the same storage for speed, so do them together or keep this bound. Run `just bench-kuic count` on `sent_packets`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1UCA9JRV.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-G8NK6NAT.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-WUPCJQY2.
```

## Related

- [QUIC engine fast path](/quest/0.24/relay-fast-path/quic-engine.md)
