---
title: Standards
description: How this project relates to IETF moq-transport, MSF, LOC, and our own drafts
---

# Standards

The [IETF MoQ working group](https://datatracker.ietf.org/group/moq/about/) is standardizing Media over QUIC. This project tracks the IETF specs and interoperates with third-party relays, while focusing on a simpler profile (`moq-lite` + `hang`) you can ship today.

| Spec | Scope | Support here |
| --- | --- | --- |
| [moq-transport](https://datatracker.ietf.org/doc/draft-ietf-moq-transport/) | IETF pub/sub protocol | Drafts 18, 20, and 22 by default (draft 23 opt-in); [moq-lite](/concept/moq-lite) is a forward-compatible subset. |
| [MSF](https://datatracker.ietf.org/doc/draft-ietf-moq-msf/) | IETF media catalog | Read and written; selected automatically for broadcasts ending in `.msf`. |
| [LOC](https://datatracker.ietf.org/doc/draft-ietf-moq-loc/) | IETF low-overhead frame container | Supported as a `hang` container kind (`container=loc`). |
| [moq-lite](/draft/moq-lite), [hang](/draft/moq-hang), etc. | Project Internet-Drafts | Normative wire specs for this repo, published from [`drafts/`](https://github.com/moq-dev/moq/tree/main/drafts). |

## moq-transport interoperability

Clients and relays negotiate `moq-lite-07` first and fall back to `moq-transport` drafts 18, 20, or 22 automatically.

What works across `moq-transport`:

- Bidirectional live `PUBLISH_NAMESPACE`, `SUBSCRIBE_NAMESPACE`, `SUBSCRIBE`, `FETCH`, datagrams, and `SETUP`/request authorization tokens.
- Transparent relay bridging between `moq-lite` and `moq-transport` clients.
- Optional extensions that degrade cleanly: [cluster](/draft/moq-cluster), [solicit](/draft/moq-solicit), [hidden](/draft/moq-hidden), [namespace-count](/draft/moq-namespace-count), [flate](/draft/moq-flate), and [ID timestamps](/draft/moq-timestamp).

Intentional limits (our `moq-transport` layer enforces `moq-lite`'s simpler product model):

- **Pull only**: unsolicited single-track `PUBLISH` offers and `SUBSCRIBE_TRACKS` are refused. Rust does accept the paused `PUBLISH`es that answer its own `SUBSCRIBE_TRACKS`.
- **One publisher per path**: a `SUBSCRIBE` resolves to the single winning route rather than fanning out to every matching publisher.
- **Fetch and subgroups**: Rust and JavaScript serve ascending multi-group `FETCH`. Descending ranges and non-zero subgroups are refused.
- **No publisher identity or PROBE**: `moq-transport` carries neither stream identities (so cross-route failover restarts instead of resuming) nor bandwidth `PROBE`.

[`INTEROP.md`](https://github.com/moq-dev/moq/blob/main/rs/moq-net/INTEROP.md) lists everything a third-party peer observes, including where we deliberately deviate from the drafts.

To test draft 23 explicitly, pass `--connect-version moq-transport-23` on clients (or `--listen-version moq-transport-23` on relays, `versions: ["moq-transport-23"]` in JS).

## MSF

The MoQ Streaming Format is the IETF catalog, overlapping with the [hang catalog](/concept/hang). Broadcasts ending in `.msf` select it automatically (or override with `--catalog-format msf|hang`).

A catalog can list tracks from another broadcast by namespace. Readers before `moq-mux` 0.22.5 and `@moq/watch` 0.22.1 play such a track from the catalog's own broadcast instead, so upgrade players before publishing one.

## LOC

The Low Overhead Container carries per-frame timestamps and properties without CMAF overhead. Select it where supported (for example `container=loc` in [GStreamer](/bin/gstreamer)).

## Interop testing

Test against any third-party MoQ relay with `moq`:

```bash
ffmpeg -re -f lavfi -i testsrc=size=1280x720:rate=30 -f lavfi -i sine=frequency=440 \
    -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -c:a aac \
    -f mpegts -pes_payload_size 0 -muxdelay 0 - \
| moq --connect https://relay.example.com --broadcast test.hang import ts

moq --connect https://relay.example.com --broadcast test.hang export ts | ffplay -
```

Add `RUST_LOG=info,moq_net=debug` to log the negotiated protocol version, or `--connect-tls-insecure` on a local self-signed relay.
