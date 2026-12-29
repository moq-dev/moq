---
title: Reports and feedback
description: Publish per-rendition stats and collect viewer feedback
---

# Reports and feedback

Publish per-rendition stats and solicit viewer feedback over MoQ ([Stats](/concept/stats#media-reports)). A `--listen` publisher's `transport.rate` is the highest send estimate among the viewers reading its media, or the relay connection's when it also dials one with `--connect`; the other transport fields describe only that connection. With `--echo-path`, viewers need publish access under that path. `--echo-path`, `--echo`, and `export echo` are deprecated: 0.23.0 replaces `.echo` broadcasts with feedback over `LISTEN`/`PUBLISH`.

```bash
moq ... --broadcast event import --report --echo-path viewers ts < feed.ts
moq ... --broadcast event export report       # publisher stats as JSON lines
moq ... --broadcast event export health       # graded health verdicts
moq ... --broadcast event export --echo alice ts > out.ts
moq ... --broadcast event play --echo alice
moq ... --broadcast viewers export echo       # collect viewer feedback
```
