# [XS] Take kodecs-rtmp events without names

## Goal

moq-rtmp handles a read without copying the app name and stream key into every message event.

## Plan

From the 2026-12-15 security scan (ANT-2026-LIZUWDUF): `kodecs-rtmp` 0.4 cloned both strings per message, and moq-rtmp ignored them. moq-rtmp now runs on 0.5's roles, whose messages carry no names, and reads rates exactly from `onMetaData`. What remains is to test memory for one read full of small messages under long names.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-LIZUWDUF.
```

## Related

- [Audit leftover kodecs workarounds](/quest/0.22.x/kodecs-apis/README.md) - tracks adopting the redesigned kodecs APIs from moq-dev/kodecs#449
