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

- **Encryption**: set `MOQ_SRT_PASSPHRASE` (10–79 UTF-8 bytes) or `--passphrase` for AES encryption (AES-128 by default). `--pbkeylen 16|24|32` (`MOQ_SRT_PBKEYLEN`) sets the AES key length in bytes: a `--connect` dial encrypts with it (or `?pbkeylen=` in its URL), while a `--listen` listener refuses callers with a shorter key.
- **Untrusted publishers**: a listener bridges only the `--broadcast` you name, whatever resource the stream ID names, but an exported catalog may play tracks from any broadcast within the root the `moq` session dialed that it can read. If you don't trust the publisher, dial its own root (`--connect https://relay.example.com/<publisher>`), so its catalog can only name its own broadcasts.
- **Modes**: default mode demuxes MPEG-TS into tracks (use `--program <num|all>` for MPTS). Pass `--passthrough` at both ends to relay raw 188-byte packets (scrambled streams, full MPTS) unmodified. It drops packets before the first group and any that miss their release time.

## Timing and reconnects

- `export srt` uses the larger of `--latency` (default `500ms`) and the receiver's requested latency for its release delay (remuxing requires at least `1s`).
- Each SRT ingest connection publishes under a fresh [identity](/concept/moq-lite#publisher-identities), replacing a stale connection cleanly. Use `--follow` and `--stitch` on `export srt` to follow publisher returns or replacements on the same connection.
- An encoder that shuts its connection down finishes the broadcast; one that goes silent aborts it after SRT's 5 s idle timeout.

Embed SRT in Rust with [`moq-srt`](https://docs.rs/moq-srt).
