---
title: MoQ vs HLS/DASH
description: Why MoQ beats segmented HTTP delivery on latency without giving up scale
---

# MoQ vs HLS/DASH

HLS and DASH won distribution because HTTP is stateless and cacheable, so
ordinary CDNs fan it out. Their weakness is latency: a few seconds for LL-HLS and LL-DASH on a good
network, and much more for conventional segments, with the exact figure set by
the encoder, CDN, and player.

The [HLS migration guide](/migrate/hls) shows how to keep existing HLS players
while a MoQ player and exporter read the same broadcast.

## The problem

A player downloading whole segments in sequence can get stuck waiting for
one segment when the network slows down. Switching renditions usually has to
wait for a segment boundary. Low-latency variants let the player fetch parts
as the encoder produces them, shortening that wait.

## What MoQ does instead

Segments become groups, each on its own QUIC stream, streamed as they're
produced. With newest-first delivery, a new group gets a higher priority
than the stalled one, so the player sees the fresh group arrive (possibly at a
lower rendition) while the old one starves. Past the viewer's latency budget,
the old group is skipped: a stutter and a jump forward, like conferencing,
instead of a buffering spinner. The [web player](/lib/js/watch) prioritizes
audio over video by default to reduce gaps in the sound.

The viewer still controls the buffer. A subscription that asks for a 10 s
budget behaves like HLS; one that asks for 100 ms behaves like a video call.
Same protocol, same relay, same broadcast.

## Why not HTTP/3?

HTTP/3 also puts requests on independent QUIC streams. With MoQ over
WebTransport, one subscription lets the sender open a stream per group as
soon as it has data. For HTTP players, the [HLS gateway](/bin/hls#how-export-works)
serves HLS and DASH once the catalog declares a join interval. It packages
the media as CMAF, so the player must support the original codecs.

## How to build it

- **Relay & CDN**: run [moq-relay](/setup/prod) (or a [cluster](/bin/relay/cluster)) behind UDP+TCP 443, or use a managed MoQ CDN ([Hosting](/setup/hosting)).
- **Playback & ABR**: embed [`<moq-watch>`](/lib/js/watch) in the browser (add [`moq transcode`](/bin/cli/transcode) for on-demand ABR ladders, and [`moq export hls`](/bin/hls) for legacy HTTP players).
- **Tuning**: see [Media & latency](/guide/media) for codecs, GOP sizing, and `delay` settings.
