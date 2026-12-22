---
title: Redundant Ingest
description: Protect against publisher or network failures without corrupting broadcast identity
---

# Redundant ingest

Pick the redundancy model that matches what must survive:

| Setup | Failure behavior |
| --- | --- |
| **Independent publishers, one path** | Automatic failover to the backup stream (as a restart). |
| **Independent publishers, separate paths** | Subscriber sees both and decides how/when to switch. |
| **One publisher, multiple routes** | Seamless mid-group resume across relay/CDN paths. |

Every independent encoder mints its own [publisher identity](/concept/moq-lite#publisher-identities), even when reading the same source; never share an identity across independent encoders. See [Identity and recovery](/concept/identity) for the contract.

## Independent publishers on one path

Run two publishers on separate hosts/relays connected in a [cluster](/bin/relay/cluster), both publishing the same broadcast path (e.g. `event.hang`):

```bash
# Publisher A
moq --connect https://ingest-a.example.com/anon --broadcast event.hang \
    import hls https://source-a.example.com/live/index.m3u8

# Publisher B
moq --connect https://ingest-b.example.com/anon --broadcast event.hang \
    import hls https://source-b.example.com/live/index.m3u8
```

- **How selection works**: relays rank both identities deterministically (lowest route cost wins; ties break consistently across the mesh). When the active publisher disconnects, followers switch cleanly to the backup as a new broadcast.
- **Frozen source detection**: if a publisher's source freezes while its connection stays up, enable `--cluster-standby` (`cluster.standby = true`) on the reading relay or client so it monitors the backup's metadata and fails over automatically when the primary goes silent. Every hop from each publisher to that node must speak `moq-lite-07` or newer.
- **MPEG-TS output**: pass `--stitch --follow 10s` on `moq export ts` to transition across a replacement publisher as a marked discontinuity instead of exiting ([retention and latency](/bin/cli#retention-and-latency)).

## Independent publishers on separate paths

Publish under distinct names (such as `event/a.hang` and `event/b.hang`) when your subscriber or operator UI needs explicit control over switching or side-by-side comparison.

## One publisher through several routes

Distribute a single publisher's broadcast across multiple clustered relays or [multiple CDNs](/concept/moq-lite#multiple-cdns) (all sharing one publisher identity). When one route fails, subscriptions resume mid-group from the first missing frame without restarting decoders, provided every hop runs `moq-lite-07` or newer (older hops and `moq-transport` lose the identity) and the surviving route still holds those frames.

For downstream **SMPTE ST 2022-7** hitless RTP pairs from a constant-rate TS source, run two [`moq export ts --passthrough --rtp`](/bin/ts#passthrough-mode) exporters from one broadcast, with the same `--rtp-rate` and SSRC and clocks within a minute of each other. To protect ingest hitlessly, merge redundant legs upstream before a single importer.
