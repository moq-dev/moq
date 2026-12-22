# [XS] Take kodecs-srt's bounded drain

## Goal

An SRT connection whose peer has gone ends as soon as the data it received is released, and a late drop logs at debug.

## Plan

From the 2026-12-15 security scan (ANT-2026-4GENAZBH, OE8AJE73). The fix plan is in private advisory [GHSA-q8j5-vv83-x362](https://github.com/moq-dev/kodecs/security/advisories/GHSA-q8j5-vv83-x362). Keep its details out of the PR, commits, and test comments until it publishes.

Since [#13042](https://github.com/moq-dev/moq/pull/13042), a relay embedding `moq_srt::Server::feed` runs this code too. Bump `kodecs-srt`, and test through `rs/moq-srt` with a caller that disappears mid-stream. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-4GENAZBH.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-OE8AJE73.
```

## Waiting

- moq-dev/kodecs: a `kodecs-srt` release after 0.6.1 closes [moq-dev/kodecs#444](https://github.com/moq-dev/kodecs/issues/444). Check: that issue is closed and crates.io lists the version.
