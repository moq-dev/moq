---
title: Inspect a relay
description: See what is live on a relay, watch it change, read a group, and read its stats
---

# Inspect a relay

Use [`moq`](/bin/cli) with the session's own auth or query the relay's
[HTTP endpoints](/bin/relay/http). For production, replace the local
`just dev` URL and add a `?jwt=` token.

| Question | MoQ | HTTP |
| --- | --- | --- |
| What is live? | `moq --connect <url>/<path> announced [prefix]` | `GET /announced/<path>` |
| What changes? | `moq ... announced [prefix] \| cat` | (none) |
| What is in a group? | `moq ... --broadcast <name> fetch <track>` | `GET /fetch/<path>/<name>/<track>` |
| Is the media playable? | `moq ... --broadcast <name> export preflight` | (none) |

## Check a broadcast

```bash
moq --connect http://localhost:4443/anon --broadcast demo/bbb.hang export preflight --window 10s
```

Save the single JSON report to share a diagnosis. An empty `failures` list
means the checks passed. Otherwise the command exits nonzero and each failure
names the layer, the rendition when applicable, and the evidence.

The check follows the catalog throughout the window, including audio or
video added after startup. The report covers the latest enabled renditions.
If the final catalog lists audio or video but disables every rendition,
the catalog check fails. When a publisher removes all its finished tracks
during shutdown, the report keeps their measurements.

`platform` names the host OS and each rendition lists the compiled `decoders`
that accept its configuration. An empty list fails the codec check. This
uses the native player's selection rules before probing a device. No decoder
runs. A sync point is the first media frame of a group, so intra-refresh
video needs no IDR.

Each rendition reports time to first sync, longest sync interval, frame and
byte counts, bitrate, cadence and timestamp steps. Time to first sync
includes discovery and catalog subscription. Fields ending in `_us`
use microseconds. Rates need two distinct timestamps and exclude the final
frame, whose duration may still be unknown. Skew compares the furthest audio
and video timestamps at the end of the run. A pause or delivery gap excludes
that rendition from skew until media resumes. Gaps report the count and
upper bound on missing time and restart timestamp continuity. [CLI limits](/bin/cli#reports-and-feedback)
control which differences fail.

`publisher.samples` holds the last two publisher reports used to grade
[health](/concept/stats#health). Without a stats track, `publisher.verdict` is `unknown`
and the media checks still run. A clean withdrawal of this publisher gives
`unannounce: "clean"`. A publisher still live at the deadline gives
`"not_observed"`, which passes.

## What is live

```bash
moq --connect http://localhost:4443/anon announced
curl http://localhost:4443/announced/anon
```

Both name broadcasts by path, relative to the path in the URL, and both use
that path for auth, so a token rooted at `rooms/123` lists only its room.
`curl` prints a snapshot, one path per line. `moq announced` keeps running and
redraws the list in place as broadcasts start and end, until you stop it.
`moq announced room` narrows either to one prefix.

Both list announced prefixes, which by convention are broadcast paths. A
segment starting with `.` stays hidden unless the URL path or `prefix` names
it, which keeps the relay's own `.stats` out of the listing.

## What changes

```bash
moq --connect http://localhost:4443/anon announced | cat
```

Piped, `moq announced` prints `+ path` for each broadcast already announced,
then `+ path` and `- path` as broadcasts come and go, and `--json` prints
`{"path": "room/alice", "active": true}` per line instead. It exits non-zero if
the session ends, so a script can tell a lost relay from a quiet one. `curl`
has no equivalent: `/announced` is a snapshot.

## What is in a group

```bash
moq --connect http://localhost:4443/anon --broadcast demo/bbb.hang fetch catalog.json | jq
curl http://localhost:4443/fetch/anon/demo/bbb.hang/catalog.json | jq
```

Both write the frame payloads of one group back to back: the newest group, or
the one that starts at `--group 42` (`?group=42`) in the track's timescale.
`moq fetch --json` prints one line per frame instead,
`{"group": 42, "frame": 0, "size": 1234, "payload": "<base64>"}`, with the
group's start, which shows where the frames split.

`fetch` takes the track name literally. `/fetch` splits its path on the last
`/`, so it cannot reach a track whose name contains one. Both give up after 30
seconds, and `moq fetch` exits non-zero when the broadcast or group is missing. A
group past the live edge of a track fed over `moq-lite-07` is waited for
until it is produced.

## Stats

[Full mode](/bin/relay/config#stats) publishes counters as broadcasts under
`.stats`. Aggregate mode exposes totals only on the internal [`/metrics`](/bin/relay/http#get-metrics) endpoint.
Dial the `.stats` path, which the token must cover:

```bash
moq --connect http://localhost:4443/.stats announced
moq --connect http://localhost:4443/.stats --broadcast node/local/host fetch totals.json | jq
curl http://localhost:4443/fetch/.stats/node/local/host/totals.json | jq
```

The node name (`local/host` here) is `stats.node`. Each fetch returns the
newest group of cumulative counters: a full snapshot followed by merge-patch
deltas, one per line. `totals.json` sums each tier's traffic and sessions.
`bucket.<epoch>.json` (`<bucket>/bucket.<epoch>.json` at `stats.depth` 1 or more,
one per counter run, named in the broadcast's track listing) carries a bucket's traffic per
broadcast path and sessions per stats label.
A subscriber may also ask for `<path>/prefix.json`, one broadcast prefix rolled
up with each child, produced only while held. Fetch twice and divide by the
interval for a rate. [Stats](/concept/stats) describes every field.
