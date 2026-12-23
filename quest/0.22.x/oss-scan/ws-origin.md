# [XS] Refuse cross-origin WebSockets that carry a client certificate

## Goal

A WebSocket upgrade that presents a client certificate and an `Origin` other than the relay's own is refused.

## Plan

From the 2026-12-15 security scan (ANT-2026-OOEKNQKS).

Decided 2026-12-22 (maintainer): ✅ refuse, with no allow-list (rejected: ignoring the certificate, which fails later and less clearly; leaving it and documenting the risk). A certificate identifies the machine, not the page.

Check in `rs/moq-relay/src/websocket.rs`, count it like other refusals, and document it beside `web.https.root` in `doc/bin/relay/auth.md`. Behavior: cross-origin browser apps that sign in by certificate stop working; tokens and native clients are unaffected.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-OOEKNQKS.
```
