---
title: hang
description: "The media layer: a WebCodecs-shaped catalog, timestamped containers, and data tracks"
---

# hang

`hang` is the media format built on top of [moq-lite](/concept/moq-lite): a live JSON catalog describing available tracks and codec configs, plus simple timestamped frame containers modeled on [WebCodecs](https://www.w3.org/TR/webcodecs/) so browsers decode directly. Plaintext media broadcasts end in `.hang` by convention. The wire spec is [draft-lcurley-moq-hang](/draft/moq-hang).

## Catalog

`catalog.json` is a compressed track listing renditions and their decoder configurations. It updates live as tracks appear, change bitrate/size, or turn off.

A catalog holds at most 1 MiB of JSON and 256 video, audio, text, and thumbnail renditions. Publishers refuse the rendition that would pass either limit, and readers refuse a catalog over it. An `include` isn't a rendition: a catalog lists at most 256 of them, and each one's broadcast has a catalog with limits of its own.

```json
{
  "video": {
    "renditions": {
      "hd": {
        "codec": "avc1.64001f",
        "description": "0164001f...",
        "codedWidth": 1280,
        "codedHeight": 720,
        "container": { "kind": "legacy" }
      }
    }
  },
  "audio": {
    "renditions": {
      "en": { "lang": "en", "codec": "opus", "sampleRate": 48000, "numberOfChannels": 2, "container": { "kind": "legacy" } }
    }
  }
}
```

Video and audio renditions mirror WebCodecs `VideoDecoderConfig` and `AudioDecoderConfig` (H.264, H.265, VP8, VP9, AV1, AAC, Opus, etc.). A track name always keeps its fixed decoder identity (codec, description, sample rate, channels); if those change, the publisher opens a new track name while updating the catalog.

Key catalog features:

- **Labels, language, and preference**: set `label` for track pickers, BCP-47 `lang` on audio/text tracks (matched automatically against browser preferences), and signed `preference` (default `0`; e.g., `-1` for a fallback codec rung). Audio renditions with `autoselect: false` stay available for an explicit track or language choice while automatic selection skips them.
- **Disabled renditions**: `enabled: false` signals a paused/unavailable rendition so players skip it without dropping its entry.
- **Finished tracks**: a track that ends cleanly stays listed with its `start` and `end`, so players know exactly when its last frame or caption leaves the screen. Rust publishers keep up to 64 of them, each until live media passes its end by the track max age.
- **Cross-broadcast references & `include`**: a rendition or root `include` map can point to a relative broadcast path (for example, a transcoder ladder referencing the source's original rendition without duplicating bytes). Including a broadcast subscribes to nothing on its own (`@moq/watch` opens each included broadcast's catalog up front, and subscribes to its media only when a rendition is selected).
- **Sync (`sync.interval` & `sync.clock`)**: `sync.interval` declares the broadcast's longest GOP so [HLS export](/bin/hls) can align segments across renditions. Pass your encoder's GOP as a hint and Rust publishers declare it in the first catalog instead of measuring it. `sync.clock` maps PTS zero to wall time so independent sibling broadcasts (such as multi-camera setups) can align on one clock. In the browser, wrap their players in [`<moq-sync>`](/lib/js/watch#playing-in-step).
- **Timing hints (`jitter`, `delay`, `warmup`)**: how much media a rendition writes behind a frame's timestamp (`jitter`), and how far it trails the others (`delay`), both in milliseconds; players buffer at least `delay` + `jitter`. Publishers declare them only when the encoder, ingested stream, or caller supplies them, not from measurement unless an importer [opts in](/lib/rs/moq-mux). Audio renditions may also declare `warmup` (milliseconds): decoder pre-roll after a non-continuous join (such as 80 ms for Opus) that players decode from the group start, present starting at `start + warmup`, and join that much earlier.
- **Color & spatial metadata**: video renditions can carry HDR color info (`color`) and VR projection/stereo metadata (`projection`, `stereo`); audio can declare `"layout": "ambisonic"`.
- **Media reports (`stats`, `echo`)**: optional catalog hooks for publisher stats and viewer feedback (`echo` is deprecated, replaced by `feedback` in 0.23.0); see [Stats](/concept/stats#media-reports).
- **Custom extensions**: the catalog root is extensible: add your own namespaced section (such as `com.example.meta`) and readers ignore unknown keys.

## Text and thumbnails

- **Text (`text`)**: captions, subtitles, and live transcripts live on separate tracks (`vtt`, `ttml`, `utf8`, `transcript`, or `cea608`) with `lang` and `role`, so viewers download only the language they enable.
- **Thumbnails (`thumbnail`)**: periodic preview images (`image/jpeg`, `image/png`, `image/webp`, `image/gif`) where each group holds one complete image, allowing grid previews without subscribing to full video. `hang::thumbnail::Consumer` (Rust) and `Thumbnail.Consumer` (`@moq/hang`) join at the latest still, or read the stills covering a time range oldest first. Live previews keep only the newest, so fall back to video when a range is empty. `@moq/watch`'s `Thumbnail.Reader` exposes the live still as a `Blob`.

## Data tracks

Application data such as chat, telemetry, or state lives in `json` or `binary` catalog sections:

```json
{
  "json": {
    "tracks": {
      "chat": { "mode": "stream" },
      "status": { "mode": "snapshot" }
    }
  },
  "binary": {
    "tracks": {
      "state": { "mode": "snapshot", "mime": "application/cbor" }
    }
  }
}
```

- **`snapshot`**: lossy latest state; each group supersedes the previous one (JSON tracks use merge-patch deltas within a group).
- **`stream`**: ordered, lossless append log in a single group.

Use [`moq-json`](/lib/rs/moq-json) or [`@moq/json`](/lib/js/json) to read and write JSON tracks (plus a raw sliding-window mode).

## Transport streams

A broadcast can also carry a raw MPEG-TS multiplex whole in the `mpegts.passthrough` catalog section (used by `moq import ts --passthrough` for scrambled services or byte-exact relay; see [MPEG-TS](/bin/ts#passthrough-mode)).

## Container

Each media rendition specifies its frame layout in `container.kind`:

| Kind | Frame layout | Best for |
| --- | --- | --- |
| `legacy` | Varint microsecond timestamp + codec payload | Default. Self-contained timestamps on every transport. |
| `cmaf` | `moof` + `mdat` | fMP4 passthrough for HLS/DASH interop. |
| `loc` | Property block + payload | IETF [LOC](/concept/standard#loc) interop. |
| `raw` | Codec payload only (uses transport timestamp) | Zero framing overhead for streams without B-frames (`moq-lite-07`). |
| `cts` | Varint composition offset + codec payload | Reordered video on timed tracks (`moq-lite-07`). Decode only for now; publishers refuse it. |

## Groups and keyframes

Every video group begins with a keyframe (one GoP). That lets relays drop whole stale groups under congestion and lets new viewers join cleanly without broken references. Audio frames are independent; first-party encoders pack ~100 ms per group by default to keep stream count low.

## Your own format

`hang` is optional. If you control both ends, publish raw tracks with any framing you want; the relay never inspects payloads. [MoQ Boy](/bin/demo) mixes `hang` media tracks with custom JSON command and status tracks in the same broadcast.
