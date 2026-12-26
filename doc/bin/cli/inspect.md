---
title: moq announced and fetch
description: List live broadcasts and read a track from the command line
---

# moq announced and fetch

## Announced

```bash
moq --connect https://relay.example.com/anon announced [prefix] [--json]
```

Follows live announcements over MoQ (updates in place on a TTY; emits `+ path` / `- path` or JSON lines when piped). See [Inspect a relay](/bin/inspect).

## Fetch

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang fetch catalog.json | jq
moq ... fetch video/hd --group 42000 --json
```

Writes one group (latest by default, or `--group <start>`) to stdout.
