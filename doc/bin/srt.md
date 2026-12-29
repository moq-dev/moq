---
title: SRT
description: SRT contribution and playback gateway
---

# SRT

`moq import srt` accepts SRT pushes (`--listen`) or pulls from remote SRT encoders (`--connect`); `moq export srt` serves SRT players or pushes to remote SRT servers. Carries MPEG-TS in either [semantic or passthrough](/bin/ts) mode.

```bash
# Accept an SRT contribution push
moq --connect https://relay.example.com/anon --broadcast event.hang import srt --listen '[::]:9000'

# Serve a broadcast over SRT
moq --connect https://relay.example.com/anon --broadcast event.hang export srt --listen '[::]:9000'
ffplay srt://localhost:9000

# Pull from a remote SRT encoder
moq --connect https://relay.example.com/anon --broadcast event.hang \
    import srt --connect 'srt://encoder.example.com:9000?streamid=live/cam'
```

- **Encryption**: set `MOQ_SRT_PASSPHRASE` (10–79 UTF-8 bytes) or `--passphrase` for AES encryption (AES-128 by default). `--pbkeylen 16|24|32` (`MOQ_SRT_PBKEYLEN`) sets the AES key length in bytes: a `--connect` dial encrypts with it (or `?passphrase=` and `?pbkeylen=` in its URL), while a `--listen` listener refuses callers without a matching passphrase or with a shorter key.
- **Untrusted publishers**: a listener bridges only the `--broadcast` you name, whatever resource the stream ID names, but an exported catalog may play tracks from any broadcast within the root the `moq` session dialed that it can read. If you don't trust the publisher, dial its own root (`--connect https://relay.example.com/<publisher>`), so its catalog can only name its own broadcasts.
- **Modes**: default mode demuxes MPEG-TS into tracks (use `--program <num|all>` for MPTS). Pass `--passthrough` at both ends to relay raw 188-byte packets (scrambled streams, full MPTS) unmodified. It drops packets before the first group and any that miss their release time.

## Timing and reconnects

- `export srt` uses the larger of `--latency` (default `500ms`) and the receiver's requested latency for its release delay (remuxing requires at least `1s`).
- Each SRT ingest connection publishes under a fresh [identity](/concept/moq-lite#publisher-identities), replacing a stale connection cleanly. Use `--follow` and `--stitch` on `export srt` to follow publisher returns or replacements on the same connection.
- `export srt --listen` treats a broadcast that already finished as absent: a player that joins or reconnects during its `import --linger` stays connected without media until a live publisher takes the path. A player already watching gets the rest of it. `export srt --connect` still pushes finished broadcasts.
- An `export srt --listen` player starts once the broadcast produces a new group, up to one group (usually a keyframe interval) after it joins.
- An encoder that shuts its connection down finishes the broadcast; one that goes silent aborts it after SRT's 5 s idle timeout.

## Link health

Every 5 s, and once more as it ends, each connection logs an `SRT link` line, which tells a fault on the SRT leg from one further up the chain. Counts cover the line's `interval`:

| Field | Meaning |
| --- | --- |
| `rtt` | Smoothed round trip, as the receiving end measures it (omitted until measured). |
| `packets` | Media packets, each counted once however often it was sent. |
| `lost` | An import counts the gaps it saw. An export counts what the player reported missing, which can name one packet more than once. |
| `retransmitted` | Packets sent again to repair loss. |
| `dropped` | Packets given up on as too late, each a hole in the output: raise the latency, or lower the bitrate to what the link carries. An export sees only what it gave up on itself, not what the player skipped. |
| `buffer` | Media held: on an import, received and waiting for its release; on an export, sent or queued but not yet acknowledged. |
| `latency` | The negotiated latency. An import's `buffer` well under it leaves little time for repairs, and an export's `buffer` nearing it means the player is falling behind. |

`moq import --report srt` also publishes each import connection's `rtt`, `buffer`, and total lost, retransmitted, and dropped packets in the `ingest` section of its broadcasts' [media reports](/concept/stats#contribution-link).

Embed SRT in Rust with [`moq-srt`](https://docs.rs/moq-srt).
