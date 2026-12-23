# [XS] Take kodecs-rtmp events without names

## Goal

moq-rtmp handles a read without copying the app name and stream key into every message event.

## Plan

From the 2026-12-15 security scan (ANT-2026-LIZUWDUF). `kodecs-rtmp` clones both strings per message, and moq-rtmp ignores them. kodecs already plans to remove them (`quest/m2/kodecs-rtmp-events.md` there). Bump it here, and test memory for one read full of small messages under long names.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-LIZUWDUF.
```

## Waiting

- moq-dev/kodecs: a `kodecs-rtmp` release drops the names from per-message events. Check: `quest/m2/kodecs-rtmp-events.md` is gone from its `main`, and crates.io lists a version with that change.
