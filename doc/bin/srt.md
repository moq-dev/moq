---
title: SRT
description: SRT contribution and playback
---

# SRT

`moq import srt` accepts SRT pushes (`--listen`) or pulls from a remote SRT
source (`--connect`); `moq export srt` serves SRT to players or pushes to a
remote. By default, the gateway demuxes and remuxes MPEG-TS. The same codecs and behavior as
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

A `--connect` URL needs a `streamid` query or a path. A listener bridges one
`--broadcast`, so a caller can omit its stream ID or leave it empty. A bare
ID also uses the listener's direction. A mode-only ID such as `#!::m=request`
uses the configured broadcast. An explicit `m=request` on import or
`m=publish` on export is refused.

For AES encryption, set `MOQ_SRT_PASSPHRASE` to a shared UTF-8 passphrase
of 10 to 79 bytes. It applies to every SRT stage and keeps the secret out
of shell history and process listings. A listener requires the same value
from every caller. For separate passphrases, use `--passphrase` per stage.
A dial also accepts `?passphrase=…` in its SRT `--connect` URL, which
conflicts with the flag or environment variable.

`--pbkeylen` or `MOQ_SRT_PBKEYLEN` sets the AES key length in bytes: `16`
(AES-128, the default), `24` (AES-192), or `32` (AES-256). A dial encrypts
with it, and also accepts `?pbkeylen=…` in its URL. A listener takes it as a
minimum: `--listen` with `--pbkeylen 32` refuses AES-128 and AES-192 callers
during the handshake. Both need a passphrase.

## Choosing a mode

Use `--passthrough` at both ends to carry a whole multiplex, including
scrambled streams, private PIDs and stuffing. The gateway preserves the
188-byte packets from the first group it can publish. It needs recurring
PAT and PMT packets and recurring PCRs on the first program's clock PID.
It cannot recover packets lost in transit.
See [MPEG-TS passthrough](/bin/ts#passthrough-mode) for join and clock behavior.

```bash
moq --connect https://relay.example.com/anon --broadcast mux.hang import srt --listen '[::]:9000' --passthrough
moq --connect https://relay.example.com/anon --broadcast mux.hang export srt --listen '[::]:9001' --passthrough
```

For individual programs, use the default mode. A multi-program feed needs
[`--program`](/bin/ts#programs-and-changes) to pick one or publish each
separately. It conflicts with `--passthrough`.

```bash
moq --connect https://relay.example.com/anon --broadcast event.hang import srt --listen '[::]:9000' --program all
```

## Timing and reconnects

SRT export uses the larger of `--latency` (default 500 ms) and the receiver's
requested latency for the MoQ delay. Passthrough uses this value directly.
Remuxing needs at least 1 s to fill decoder buffers. The SRT receiver adds
its own negotiated playout latency.

Each connection publishes under a fresh
[identity](/concept/moq-lite#publisher-identities), so an encoder that reconnects
while its stale connection is still open replaces it once the new feed has
declared its tracks: viewers see the broadcast restart, and their next
subscribe reaches the new feed. In semantic mode, a source that steps onto another timeline
republishes on the same connection, as [`import ts`](/bin/ts#programs-and-changes)
does; under `--program all` it ends the ingest instead. An
`export srt` stream ends with its broadcast; `--follow` and `--stitch` follow a
return or a replacement on the same connection, as they do for
[`export ts`](/bin/cli#retention-and-latency).

A semantic ingest's clock starts at the time the sender sent its first frame, which
SRT reports with each payload, rather than when the frame leaves the receive
buffer. So the catalog's `sync.clock`, and the HLS `PROGRAM-DATE-TIME` derived
from it, sit earlier by the receive latency than an arrival-time clock would.
This holds for every program under `--program all` too. Frame timestamps are
unchanged.

The Rust library is [`moq-srt`](https://docs.rs/moq-srt).
