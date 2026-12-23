# [S] Share one buffer between unread HLS responses

## Goal

Any number of unread responses for one segment, whole or a byte range, share its buffers.

## Plan

From the 2026-12-15 security scan (ANT-2026-ZFRXEGZT).

`server/routes.rs` drops the shared cut once it returns the `Bytes`, so the next request cuts another. Make the returned bytes own the cut (`Bytes::from_owner`). Holding it in the response body isn't enough: hyper hands a chunk to h2 and drops the body once any window opens.

`span` in the same file joins a range that crosses parts into a new buffer per request. Send its slices as separate chunks instead.

A client can still hold one copy of each segment, which the response-progress deadline in [http-listener](/quest/0.22.x/oss-scan/http-listener.md) bounds. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-ZFRXEGZT.
```
