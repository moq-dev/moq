---
title: Inspect a relay
description: List live broadcasts, fetch catalogs and groups, and read relay stats
---

# Inspect a relay

Inspect a running relay with [`moq`](/bin/cli) over MoQ or `curl` against its [HTTP endpoints](/bin/relay/http). In production, replace the local URL and pass `--connect-token` (or `?jwt=`).

| Question | MoQ CLI | HTTP |
| --- | --- | --- |
| What is live? | `moq --connect <url>/<path> announced [prefix]` | `GET /announced/<path>` |
| Watch live changes | `moq ... announced [prefix] \| cat` | (none) |
| Read a catalog or group | `moq ... --broadcast <name> fetch <track>` | `GET /fetch/<path>/<name>/<track>` |

<a id="announced"></a>

## What is live

```bash
moq --connect http://localhost:4443/anon announced
curl http://localhost:4443/announced/anon
```

Paths are relative to the URL path and scoped by your token. `moq announced` updates live in a terminal; piped (`| cat`), it emits `+ path` / `- path` lines (or JSON lines with `--json`). Segments starting with `.` (like `.stats`) stay hidden unless named explicitly.

<a id="fetch"></a>

## What is in a group

```bash
moq --connect http://localhost:4443/anon --broadcast demo/bbb.hang fetch catalog.json | jq
moq --connect http://localhost:4443/anon --broadcast demo/bbb.hang fetch video/hd --group 42000 --json
curl http://localhost:4443/fetch/anon/demo/bbb.hang/catalog.json | jq
```

Returns the newest group's concatenated frames, or a specific group with `--group <start>` (`?group=<start>`). Pass `--json` to `moq fetch` to inspect individual frame boundaries and base64 payloads.

## Stats

Standalone relays expose aggregate counters on [`/metrics`](/bin/relay/http#get-metrics). If an embedder [publishes stats](/concept/stats#relay-broadcasts) at `.stats/node/local/host`, connect with permission to read that prefix and request hidden announcements explicitly.

```bash
moq --connect https://relay.example.com announced .stats
moq --connect https://relay.example.com --broadcast .stats/node/local/host fetch totals.json | jq
```

`totals.json` holds cumulative counters per tier; `bucket.<epoch>.json` holds per-path traffic and per-label presence; `<path>/prefix.json` rolls up a prefix on demand. See [Stats](/concept/stats) for fields.
