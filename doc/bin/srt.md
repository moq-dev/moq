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

For AES encryption, set `MOQ_SRT_PASSPHRASE` to a shared UTF-8 passphrase
of 10 to 79 bytes. It applies to every SRT stage and keeps the secret out
of shell history and process listings. A listener requires the same value
from every caller. For separate passphrases, use `--passphrase` per stage.
A dial also accepts `?passphrase=…` in its SRT `--connect` URL, which
conflicts with the flag or environment variable.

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

SRT export uses the larger of `--latency` (default 500 ms) and the receiver's
requested latency, with a 1 s minimum like [`export ts --delay`](/bin/cli#export).
To reduce delay, check both settings. The muxer uses part of this delay to fill
the receiver's buffers and drops late frames.

A `--connect` URL needs a
`streamid` query or a path; a listener bridges one `--broadcast` and ignores
the stream id it is offered. The library is [`moq-srt`](https://docs.rs/moq-srt).

An ingest's clock starts at the time the sender sent its first frame, which
SRT reports with each payload, rather than when the frame leaves the receive
buffer. So the catalog's `sync.clock`, and the HLS `PROGRAM-DATE-TIME` derived
from it, sit earlier by the receive latency than an arrival-time clock would.
This holds for every program under `--program all` too. Frame timestamps are
unchanged.

Each connection logs `SRT link health` at `info` every 5 s and once more as it
ends, for the way it carries media: the smoothed `rtt`; the packets `lost`,
`retransmitted`, and given up `too_late` since the line before; and the media
`buffered` against the negotiated `latency`. A loss SRT repairs in time shows as
`retransmitted` with `too_late` at 0. `too_late` is the count that means the
output has a hole: on a receiver, the latency is too short for the link.
