# [S] Bound what our HTTP clients read and where they connect

## Goal

Fetching a certificate fingerprint reads no more than a fingerprint can be, and `localhost` always means loopback.

## Plan

From the 2026-12-15 security scan (ANT-2026-D8YAYKIV, 56MJR18P):

- The `http://` fingerprint fetch (`rs/moq-tokio/src/quic/backend.rs`) follows redirects, uses proxies, inflates gzip, and has no size limit. Read it in chunks up to its longest valid length, with no redirect or proxy, as `reply()` in `rs/moq-auth/src/client.rs` does. LAN discovery skips an `http://` record that carries no fingerprint, unless the operator configured a pin or other verification, which already turns this fetch off.
- `moq-auth`'s client allows plain HTTP to `localhost`, then trusts DNS for it. Pin it to loopback, as `rs/moq-relay/src/http_client.rs` does, and share one loopback check between the three copies.

[#13105](https://github.com/moq-dev/moq/pull/13105) edits `backend.rs`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-D8YAYKIV.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-56MJR18P.
```
