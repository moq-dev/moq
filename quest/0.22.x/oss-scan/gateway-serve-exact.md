# [M] Serve exactly the named broadcast from every CLI gateway

## Goal

HLS, WHEP, WHIP, RTMP, and SRT listeners serve or accept only the broadcast named by `--broadcast`. Catalog references still resolve anywhere within the session's root.

## Plan

From the 2026-12-15 security scan (ANT-2026-WKF8Y4U1, K9AGLPB9). The fix plan is in private advisory [GHSA-vfqg-qwhg-6p59](https://github.com/moq-dev/moq/security/advisories/GHSA-vfqg-qwhg-6p59). Keep its details out of the PR, commits, and test comments until it publishes.

Decided 2026-12-22 (maintainer): ✅ exact name, with references bounded by the session's root as the hang draft says (rejected: a reference-root option on four listeners; scoping references to the broadcast, which breaks transcodes that point at `../source`).

Document in `doc/bin/hls.md`, `rtmp.md`, `srt.md`, and `webrtc.md` that a gateway for untrusted publishers must dial that publisher's root. Correct the doc comment in `rs/moq-cli/src/hls.rs`.

Public API: none beyond [#13062](https://github.com/moq-dev/moq/pull/13062)'s. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-WKF8Y4U1.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-K9AGLPB9.
```

## Waiting

- moq-dev/moq: [#13062](https://github.com/moq-dev/moq/pull/13062) merges or closes, since its quest adds the reference origin this builds on. Check: its state on GitHub, then require that quest if it is still open.
