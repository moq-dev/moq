# [M] A kuic server accepts a new connection on a just-closed connection's address

## Goal

When a client opens a new QUIC connection from the same UDP address and port as one the kuic server just closed, the server routes the fresh Initial (a new Destination Connection ID) to a new connection and completes the handshake. quic-interop's kuic-to-kuic `handshakecorruption` cell passes again.

## Plan

Found 2026-12-02 by the triage of Nightly [46804888103](https://github.com/moq-dev/moq/actions/runs/46804888103) (`8d36b4c11a`): `quic-interop / kuic and kuic` reported `MISMATCH client=kuic server=kuic handshakecorruption: got failed, expected succeeded` (23 of 24 cells as expected). It passed on 11-30, when only the kuic-quinn pair failed.

From the run's `quic-interop-kuic` artifact (`logs/server/kuic_kuic/handshakecorruption/`): the client runs its transfers one after another from one socket (`193.167.0.100:58733`). The server's previous connection on that address closed at 03:58:25.96 and its close timer fired at 26.16. The client's next connection sent ten Initials (new DCID `2084644f...`) from 25.95 to 40.94 and received nothing, then hit its 15 s idle timeout ("handshake timed out"). The server logged only two of those Initials, both under the old connection's span (`drive{id=1}: got Initial packet ... using id 2084644f...`), answered each with a 53- or 55-byte packet, and never logged `accepted` for a new connection. So the endpoint delivers the new connection's Initial to the closed one's state, or a reused handle, instead of accepting it.

[moq-dev/moq#10026](https://github.com/moq-dev/moq/pull/10026) (merged 11-30, in the range) changed how a server connection drains after a close and is the first suspect. Reproduce in kuic's simulation (`rs/kuic/src/tests/sim`) with a client that reconnects from the same address right after a close, corrupting packets as the cell does. Bisect if that suspect is clean. Fix the endpoint's routing so an Initial whose DCID no connection owns starts a new connection whatever address it came from, and keep the reproduction as a test.

Agent: m3, since quic-interop is signal-only and this is a bug fix in shipped code.

Public API: none. Wire: none.

## Waiting

- Maintainer: [The simulation](https://github.com/moq-dev/moq/pull/11517) accepts a new connection during drain. Corrupting every copy of the ClientHello prefix and every reply reproduces the small ACKs and timeout even on a fresh socket. How should we handle the nightly failure?
  - Keep the routing regression test and verify the interop cell once the pinned runner is available (Recommended) - no routing failure reproduced and no handshake can finish without the missing bytes
  - Investigate a change to handshake probing - this changes recovery policy and could send more traffic on a congested path

## Related

- [Scheduled CI passes on main](/quest/0.22.0/ci/nightly/README.md) - the 12-02 triage that found it
