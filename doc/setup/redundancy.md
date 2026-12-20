---
title: Redundant Ingest
description: Protect publishers and delivery routes without confusing broadcast identity
---

# Redundant ingest

Choose what must survive: a publisher failing, a delivery route failing, or
both. Two independent publishers can announce one path for automatic switching,
or use separate paths so the subscriber chooses. Several routes carrying one
publisher's broadcast can resume the same stream.

| Setup | What a failure does |
| --- | --- |
| Independent publishers, one path | Switches to another broadcast at that path. |
| Independent publishers, separate paths | Leaves selection to the subscriber. |
| One publisher, several routes | Resumes the same broadcast on another route. |

A path and an [identity](/concept/moq-lite#publisher-identities) name one
stream, so a redundant pair is two identities. Every independent publisher
mints its own identity, even if both read the same source. Sharing one would
claim that their group and frame numbers name the same content, which
independently running importers cannot promise. See [identity and recovery](/concept/identity) for the whole contract.

## Independent publishers on one path

1. Run the publishers on separate hosts and ingress routes. Connect their
   relays into a [cluster](/bin/relay/cluster) so the viewer's relay can reach
   both. Give both publishers permission to announce the same full path.
2. Publish the same broadcast name under the same auth path. Each publisher
   keeps its own identity; `moq` creates one automatically.

For example, two HLS importers can publish `event.hang` through different
relays. Run each command on its publisher host, with its own source URL:

```bash
# Publisher A
moq --connect https://ingest-a.example.com/anon --broadcast event.hang \
    import hls https://source-a.example.com/live/index.m3u8

# Publisher B
moq --connect https://ingest-b.example.com/anon --broadcast event.hang \
    import hls https://source-b.example.com/live/index.m3u8
```

The relays must forward these announcements under the same path; publishing to
two disconnected relays does not make one a fallback for the other. The same
setup applies to other publishers, including browser capture and ingest
gateways. See [Production](/setup/prod) for TLS and authentication.

At the same path, the two identities rank like any others: the cheaper route,
then the shorter hop chain, then a hash of the identity and the path, which
every relay agrees on. One of them wins new requests while both are healthy.
When its route goes, followers switch to the other as a new broadcast: the
old one ends and `follow` yields the next. When it returns, it wins again,
again as a new broadcast. This is not a fixed primary/standby priority unless
the routes' costs make it one, and a restarted publisher takes a fresh
identity, so it may rank either way.

A publisher can also stall without its route going: an importer whose source
froze keeps its session and announcement, so the path keeps resolving to it.
Turn on `cluster.standby` (`--cluster-standby`) where the followers read, on
their relay or on a `moq` client itself, to switch past it: once no track read
from the winning publisher shows a new frame for the readers' max age (2s for
readers asking none) while another publisher's copy keeps advancing, that node
first watches each of the winning publisher's other routes for that max age,
then replaces the silent publisher with the live one at the path and its
followers switch to it, as above. With three or more publishers, the node gives
each of the others a turn, waiting twice as long after each full round, until
one shows progress. Both publishers quiet switches nothing, and the silent
publisher wins again only once the live one stops serving the path or leaves it,
or the silent one leaves the path or restarts with a newer epoch, whether or not
anyone still follows the path. Every publisher must announce the path itself
under an identity it names and reach that node over `moq-lite-07`, or publish
in that node's own process: one that crossed an older wire on the way is never
watched, even connected directly. See
[Cluster](/bin/relay/cluster) for what a standby costs.

```bash
moq --connect https://edge.example.com/anon --connect-version moq-lite-07 \
    --cluster-standby --broadcast event.hang \
    export ts --stitch --follow 10s > event.ts
```

The path stays announced across the switch, and a follower hands out the
replacement broadcast. Players that follow the path begin it. Existing
subscriptions stay on the old identity while it remains available, unless the
consumer chooses to follow the switch.

For MPEG-TS output, opt into following replacements:

```bash
moq --connect https://edge.example.com/anon \
    --connect-version moq-transport-18 --broadcast event.hang \
    export ts --stitch --follow 10s > event.ts
```

`--stitch` follows a replacement as a program switch: its catalog supplies a
new PMT and every PID flags the discontinuity. Starting a backup can cause
this switch too. The old identity keeps feeding output until the replacement's
clock and first media are usable, bounded by `--follow`, at lower subscription
priority so the replacement can acquire on a congested link. The switch drops
the old identity's buffered tail, so the new program plays at `--delay` instead
of carrying that tail as added latency. An unimpaired replacement usable within
`--follow` adds no gap. Congestion can starve the old identity sooner or leave
the replacement acquiring past the window, causing a gap. The two streams' timestamps
are not aligned, so this is still a marked program discontinuity, not hitless
failover.
`--follow 10s` also bounds waiting for a publisher after an end; choose that
window for your application. Without `--stitch`, the TS export stays on the old
identity while it is up, then fails on a replacement. Other stdout export
formats end with their broadcast; they do not follow a replacement. TS
passthrough also cannot stitch. See [CLI retention and latency](/bin/cli#retention-and-latency).

A connection that carries no identity (moq-lite 06 and older, or
moq-transport) cannot prove continuity: the receiving relay mints an identity
per announcement, so even a reconnect of one publisher through it is another
stream. Do not rely on same-path continuity through such a hop.

## Independent publishers on separate paths

Publish each stream under its own name, such as `event/a.hang` and
`event/b.hang`. The end subscriber can subscribe to both and decide whether to
switch between them, combine them, or keep them separate. This is useful when
selection should depend on the media or operator policy rather than which
publisher started last.

Each publisher produces its own stream with its own identity. The relay routes
the two paths independently; it does not align their frames or stitch their
output. The subscriber owns any transition between them.

## One publisher through several routes

Keep a single publisher identity and distribute copies of its broadcast
through multiple relays or CDNs. All copies retain its path, identity, group
numbers, and frame content.

Connect the publisher's relay to multiple peers, then make those routes
reachable from the subscriber's relay. An application can also hold sessions
to [multiple CDNs](/concept/moq-lite#multiple-cdns) feeding one shared origin
and rank its links. Do not start a second importer to create the second copy.

When the serving route fails or another route with the same identity wins, the
subscription resumes from the first frame it lacks. This needs an explicit
matching identity across every hop (moq-lite 07 on every link), routes whose copies report identical track
info (so the same protocol and draft on each), and a surviving route that can still serve
those frames within the track's max age. It preserves broadcast
continuity, but a late recovery can still miss playback deadlines. Losing the
only publisher cannot be repaired by adding routes to it.

## Hitless protection at the boundaries

For ST 2022-7 protection downstream, form both RTP legs from one broadcast.
Two [`moq export ts --passthrough --rtp`](/bin/ts#passthrough-mode) exports of a
constant-rate source send matching datagrams through independent importers and
relays; otherwise supply matching RTP packetization in the downstream system. Independent
publishers switching at one path are different broadcasts, so their output is
not a pair of identical protection legs.

To protect the input to an importer hitlessly, merge duplicate legs before a
single importer, using upstream protection equipment. That importer then
publishes one broadcast, which can travel over several MoQ routes.
