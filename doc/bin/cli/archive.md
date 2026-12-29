---
title: Archiving with moq
description: Record broadcasts to object storage or disk and replay them
---

# Archiving with moq

Record broadcasts to `file://`, `s3://`, `gs://`, or `az://` (credentials from `AWS_*`, `GOOGLE_*`, `AZURE_*` env vars) and replay them later as ordinary broadcasts. Requires `moq-lite-07` (the default) for track discovery. See [Archives](/concept/archives).

```bash
# Record everything under `event` (optional DVR pruning with --retention 1h and --retention-grace 30s)
moq --connect https://relay.example.com/anon --broadcast event export archive s3://recordings

# Serve one recorded stream under a new broadcast name (follows live recordings every --refresh, default 1s)
moq --connect https://relay.example.com/anon --broadcast event-replay.hang \
    import archive s3://recordings/event/@<token>
```

Each publisher run records under `<broadcast>/@<token>`, with uppercase letters in `<broadcast>` percent-encoded. Its replay URL is logged at start: pass that to `import archive`. `import archive` rejects `--max-age` and takes no `--linger`.
