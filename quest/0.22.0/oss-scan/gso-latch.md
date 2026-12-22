# [S] Turn off GSO and ECN only when they caused the failure

## Goal

One refused send never disables GSO or ECN for a whole socket unless the same send works without them.

## Plan

From the 2026-12-15 security scan (ANT-2026-JKDO3O16).

`rs/kuic-sock/src/udp/unix.rs` sets `max_gso_segments` to 1 and latches `sendmsg_einval` on any EINVAL or EIO, before checking whether the send used either feature or whether the retry works.

- Latch only after the fallback succeeds, and only for a send that used the feature, as `rs/moq-uring/src/udp.rs` does.
- Drop a datagram from source port 0 on receive, since no reply can reach it.

Test with a real socket. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-JKDO3O16.
```
