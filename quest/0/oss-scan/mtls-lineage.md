# [M] Judge a client certificate chain once, at the handshake

## Goal

The relay traces a client's certificate chain once per connection, when the handshake verifies it. Every later admission on that connection, over HTTPS, WebSocket, QUIC, or TLS, uses that verdict and is refused once any certificate on the path has expired.

## Plan

From the 2026-12-15 security scan (ANT-2026-LO44PZFS, USJM3SBF, N8HXKMDG). The fix plan is in private advisory [GHSA-v4rp-9g33-m5vr](https://github.com/moq-dev/moq/security/advisories/GHSA-v4rp-9g33-m5vr). Keep its details out of the PR, commits, and test comments until it publishes.

`Peer::expires` becomes the end of the chain rather than the leaf, documented in `moq-auth`, `js/auth`, and `doc/bin/relay/auth.md`. [#13092](https://github.com/moq-dev/moq/pull/13092), [#13105](https://github.com/moq-dev/moq/pull/13105), and [#12187](https://github.com/moq-dev/moq/pull/12187) edit the same file.

Public API: none beyond the documented meaning of `expires`. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-LO44PZFS.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-USJM3SBF.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-N8HXKMDG.
```
