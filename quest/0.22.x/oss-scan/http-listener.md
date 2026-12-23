# [M] Serve every HTTP listener through moq-relay's

## Goal

`moq export hls`, WHIP and WHEP, the certificate listener, and `moq auth serve` close connections that make no progress, with the same deadlines as the relay.

## Plan

From the 2026-12-15 security scan (ANT-2026-50US7AJQ, NCL2G979, E95EHOHS).

Decided 2026-12-22 (maintainer): ✅ make `moq-relay`'s listener public (rejected: a copy in `moq-cli`; moving it to `moq-tokio`, which adds axum and hyper to every client).

- Expose `rs/moq-relay/src/listener.rs` as a small public module, and serve all of `moq-cli`'s HTTP through it, including `moq_auth::Server::router()`. Deprecate `moq_auth::Server::serve` and `serve_unix`.
- Add a response-progress deadline. The idle deadline alone doesn't cover a response the client stops reading, because any small request restarts it.
- Lift the deadline when an upgraded stream is handed over (`Io::into_inner`), not when the 101 is built (`listener/idle.rs`).

[#13105](https://github.com/moq-dev/moq/pull/13105) edits `moq-cli`'s `web.rs` and `hls.rs`. Public API: additive in `moq-relay`, deprecations in `moq-auth`. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-50US7AJQ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-NCL2G979.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-E95EHOHS.
```
