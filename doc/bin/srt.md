---
title: SRT
description: SRT contribution and playback
---

# SRT

`moq import srt` accepts SRT pushes (`--listen`) or pulls from a remote SRT
source (`--connect`); `moq export srt` serves SRT to players or pushes to a
remote. The payload is MPEG-TS, so the same codecs and behavior as
[`import ts`](/bin/ts) apply: H.264/H.265 video and AAC, MP2, AC-3, E-AC-3, or
Opus audio. A lost or flagged-corrupt packet drops only its unit and the session
stays up; video freezes until the next keyframe that arrives intact. A unit,
PES header, or adaptation field that arrives whole but does not parse ends the
session with the cause.

```bash
# Accept a contribution feed and publish it
moq --connect https://relay.example.com/anon --broadcast event.hang import srt --listen '[::]:9000'

# Serve a broadcast to SRT players
moq --connect https://relay.example.com/anon --broadcast event.hang export srt --listen '[::]:9000'
ffplay srt://localhost:9000

# Pull from a remote encoder
moq --connect https://relay.example.com/anon --broadcast event.hang import srt --connect 'srt://encoder.example.com:9000?streamid=live/cam'
```

Each connection publishes under a fresh
[identity](/concept/moq-lite#publisher-identities), so an encoder that reconnects
while its stale connection is still open replaces it once the new feed has
declared its tracks: viewers see the broadcast restart, and their next
subscribe reaches the new feed. A source that steps onto another timeline
republishes on the same connection, as [`import ts`](/bin/ts#programs-and-changes)
does; under `--program all` it ends the ingest instead. An
`export srt` stream ends with its broadcast; `--follow` and `--stitch` follow a
return or a replacement on the same connection, as they do for
[`export ts`](/bin/cli#retention-and-latency).

A multi-program feed is refused unless `--program`
picks one, as for [`import ts`](/bin/ts#programs-and-changes). SRT has no
passthrough mode.

```bash
moq --connect https://relay.example.com/anon --broadcast event.hang import srt --listen '[::]:9000' --program all
```

`--latency` (default 500 ms) sets the SRT receive buffer and doubles as the
export's delay, like `export ts --delay` in the [CLI](/bin/cli#export), but no
less than that flag's 1 s default: the send-ahead that fills a receiver's
buffers comes out of the delay. A frame arriving later than that is dropped. A `--connect` URL needs a
`streamid` query or a path; a listener bridges one `--broadcast` and ignores
the stream id it is offered. The library is [`moq-srt`](https://docs.rs/moq-srt).

Each connection logs `SRT link health` at `info` every 5 s and once more as it
ends, for the way it carries media: the smoothed `rtt`; the packets `lost`,
`retransmitted`, and given up `too_late` since the line before; and the media
`buffered` against the negotiated `latency`. A loss SRT repairs in time shows as
`retransmitted` with `too_late` at 0. `too_late` is the count that means the
output has a hole: on a receiver, the latency is too short for the link.
