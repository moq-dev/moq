# [L] Identify route copies by the session that filed them

## Goal

A session ends only claims it filed, and ending one touches only the copies it closes.

## Plan

From the 2026-12-15 security scan (ANT-2026-NX8X48V4, 12CWLAMQ). The fix plan is in private advisory [GHSA-9wpx-87qc-83fr](https://github.com/moq-dev/moq/security/advisories/GHSA-9wpx-87qc-83fr). Keep its details out of the PR, commits, and test comments until it publishes.

Index live copies in `rs/kixel-net/src/route/relay.rs`, so an end finds exactly the ones it closes without walking the claims beneath its path. Held copies leave the index and return in `unhold`.

Model-check withdraw, hold, and session replacement with kla, and sweep the route cost test over unrelated claims. [#12832](https://github.com/moq-dev/moq/pull/12832) and [#12999](https://github.com/moq-dev/moq/pull/12999) edit the same file. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-NX8X48V4.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-12CWLAMQ.
```
