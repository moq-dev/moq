# [L] Reassemble kuic streams in pages bounded by credit

## Goal

Memory held for a stream's or handshake's out-of-order data never exceeds the flow-control credit spent plus one page, and inserting a frame costs its own bytes.

## Plan

From the 2026-12-15 security scan (ANT-2026-1OWMNYZI, I63T8AJT, SYWAZZOL, 3MDUKC5E). The fix plan is in private advisory [GHSA-5m4r-7r6f-4jxj](https://github.com/moq-dev/moq/security/advisories/GHSA-5m4r-7r6f-4jxj). Keep its details out of the PR, commits, and test comments until it publishes.

Decided 2026-12-22 (maintainer): ✅ small backportable fixes first ([kuic-bounds](/quest/0/oss-scan/kuic-bounds.md)), then this redesign on `main` (rejected: small fixes only; the redesign only, which holds up the patched release).

Keep contiguous in-order data as slices, and copy anything out of order into fixed-size pages allocated on first write. Property-test it against a plain byte-map model. Reordered data now costs a copy, so explain `just bench-kuic count` on `receive`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1OWMNYZI.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-I63T8AJT.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-SYWAZZOL.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-3MDUKC5E.
```
