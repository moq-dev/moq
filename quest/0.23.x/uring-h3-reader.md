# [S] Read moq-uring's HTTP/3 setup incrementally

## Goal

moq-uring decodes each byte of a WebTransport handshake once.

## Plan

From the 2026-12-15 security scan (ANT-2026-90H8HYG0).

`read_settings`, `read_connect`, and `take_connect` (`rs/moq-uring/src/quic/web.rs`) decode the whole buffer again after every read. Consume each complete frame as it arrives, preferably through one sans-IO reader in `web-transport-proto` that moq-tokio uses too. [#10281](https://github.com/moq-dev/moq/issues/10281) touches the same boundary. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-90H8HYG0.
```
