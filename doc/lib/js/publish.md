---
title: "@moq/publish"
description: Capture, encode, and publish from the browser
---

# @moq/publish

[![npm](https://img.shields.io/npm/v/@moq/publish)](https://www.npmjs.com/package/@moq/publish)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/publish)

The publisher: captures a camera, microphone, screen, or file, encodes with
WebCodecs, writes the catalog, and publishes a hang broadcast.

```html
<script type="module">
    import "@moq/publish/element";
    import "@moq/publish/ui";     // optional device picker and controls
</script>

<moq-publish-ui>
    <moq-publish url="https://relay.example.com/anon" name="room/alice.hang" source="camera">
        <video muted autoplay></video>
    </moq-publish>
</moq-publish-ui>
```

## Attributes

| Attribute | |
| --- | --- |
| `url`, `name` | Relay URL (with `?jwt=` if needed) and broadcast name. |
| `versions` | Protocol versions to offer, most preferred first, comma-separated like `moq-transport-18,moq-lite-06`. Every stable version by default. |
| `source` | `camera`, `screen`, or `file`. |
| `muted`, `visible` | `muted` stops sending audio, and `visible="never"` stops publishing video (`always` by default, the same keywords as `<moq-watch visible>`). A muted rendition stays in the catalog and its listeners stay subscribed, so the next word reaches them at once, as push-to-talk needs; they play the pause as comfort noise. By default the microphone and camera stay open, so unmuting or unhiding is instant and the browser's capture indicators stay lit. |
| `idle` | What a muted or hidden track does with its device: `hold` (default) keeps it open, `release` closes it so its capture indicator goes dark, and resuming reopens it. A screen share or file stops once both tracks are off. Clearing `source` or removing the element releases everything either way. |
| `preview` | What the nested element shows: the raw `source` (default), a decoded copy of the `encoded` stream to see what viewers get, or `none`. |
| `backend` | How a `<canvas>` preview is drawn; see [WebGPU or Canvas2D](/lib/js/watch#webgpu-or-canvas2d). `auto` (default), `webgpu`, or `2d`. |
| `announce` | When to advertise: once the `source` is live (default), or `always`. Nobody can see or subscribe to the broadcast until it is announced. To keep it out of discovery, use a hidden name with a `.`-prefixed segment; it is still subscribable by name. |
| `stats` | Publish a [stats track](/concept/stats#media-reports) named in the catalog. Off by default. |
| `echo-path` | Adapt to a single reporter under this relative path. From `room/live`, `viewers` resolves to `room/viewers`. |

Every attribute is also a reactive property, and property or UI changes reflect
back into the attributes. An invalid value is refused rather than defaulted: the
property setter throws, and invalid markup reports a browser `error` event and
suspends the element until corrected or removed. The
[README](https://www.npmjs.com/package/@moq/publish) lists types and defaults.
Removing the element only suspends it, so a reattached element resumes; call
`el.close()` to release its connection and media for good.
To share a connection the page owns, such as one whose `tokens` renew across
redials, assign it: `el.connection = new Moq.Connection({ url, tokens })`. The
element then publishes over it and suspends its own, never dialing, configuring,
or closing the assigned one; `url` and `versions` keep configuring only the
element's own. Use `effect.get(el.out.connection)` to follow connection swaps.
The assigned connection's `enabled` governs the element:
disabling a shared connection suspends every element using it, releasing camera
and microphone, and assigning an enabled one resumes the element, capture
included. Assigning `undefined` resumes the element's own connection under its
own `enabled`.
A nested `<video>` gets the raw capture stream; a `<canvas>` is drawn by the
element. `<moq-publish-support>` shows what the browser can encode.

Every source in `el.sources` reports its phase in `out.state`: `off`, `prompting`,
`live`, or `ended` with a reason, `dismissed` when permission is refused, and
`<moq-publish-ui>` shows camera and microphone failures. To retry a failed capture
without toggling the source off and on, call `retry()` on the enabled camera or microphone.

## Stats and feedback

With `stats`, the catalog names a `stats.json` track that reports, about once a
second while someone subscribes, what each rendition has sent under its catalog
ID: frames, bytes, keyframes, frames skipped because the encoder was still
busy, and the target bitrate. Its `transport` carries uptime, PROBE round-trip
time, and any send rate and counters WebTransport supplies. The encoders'
`out.stats` and the stats panel read the same counters, and a custom producer
reports through its rendition's `stats` signal. The `Broadcast` takes the same
options as `stats`, `probe`, and `echoPath` inputs, and `broadcast.out.renditions`
lists each registered rendition's kind, config and `stats`, read-only.

With `echo-path="viewers"`, `<moq-watch echo="alice">` publishes
`room/viewers/alice.echo`. Grant viewers publish access and the publisher
subscribe access under `room/viewers`. A sole reporter's receive rate caps
encoder bandwidth until it leaves, its estimate goes stale or another reporter
appears. Viewers who send no feedback do not count.

## Encoding

Video encodes while enabled, so its recent groups wait in the track's cache for
a late live join's `max`, a history range, or a fetch. The cache keeps an idle group for
30 seconds whatever `maxAge` says; `maxAge` only bounds how far back a reader
may reach into it. Audio keeps raw PCM while nobody subscribes (a track info lookup or a
fetch alone does not count), then encodes the part of that history a subscriber wants ahead
of live audio when one arrives: from a live join's
lag (its playout delay plus the codec's warmup), bounded by its max delay. A join with no
lag limit, as every join before moq-lite-07 is, gets the retained audio within its max delay. Raw audio keeps up to
`maxAge`, which for media defaults to 30 seconds (about 11.5 MB for 48 kHz
stereo f32). With `maxAge: null`, which sets no publisher limit on the media, raw
audio still keeps 30 seconds, since raw history needs a bound. The catalog and
HLS record tracks keep `@moq/net`'s zero default, since a viewer needs only
their newest group. Capture stays open. Disabling an audio encoder keeps what it retained: a
subscriber still gets that history, and it expires on its own. Players skip a
disabled rendition, so that history reaches only subscribers that ask for the
track directly. For push-to-talk, set the encoder's `muted` instead. It marks
the end of each utterance and keeps listeners subscribed through the silence.
Use Opus for immediate resume. AAC restarts at each mute, disable, or capture
gap and discards its buffered lookahead, which can clip the last few dozen
milliseconds before the break.

A `voice` source, which the microphone is, does the same on its own while its
talker is silent. Each frame is scored as libopus scores it for DTX at the
complexity browsers and the Rust publisher encode with: its tonality analysis
tells speech from steady noise, so a fan switched on mid-call stops sending
within a second or so (SILK's detector decides alone at 8 and 12 kHz). Once it has
scored 200 ms of silence nothing more is sent and the end is declared, so
listeners play comfort noise instead of receiving encoded silence. Noise as
loud as the talker, within 25 dB of their speech, keeps sending, as it does in
libopus; so does any noise before they first speak, since the analysis's first
scored frame sets the level it is judged against. Speech reopens the gate with the 20 ms before it, which keeps most soft
onsets the detector scores late; a faint one it misses entirely is still
clipped.
Music and sources without a kind always send.

Pass `onDemand: "off"` to `Publish.Broadcast` to encode audio continuously too.
`onDemand: "all"` also gates video, which then loses its unsubscribed past.
Bandwidth reservations still follow subscriptions; unwatched video uses its
configured bitrate.

The video encoder follows its share of the connection's send-rate estimate, so
several publishers on one connection do not each target the whole uplink.
Where the browser honors a per-frame quantizer (Chrome's VP9 and AV1, and its
hardware H.264 and HEVC on macOS), it encodes at constant quality under a hard
peak at that bitrate: a calm or static scene sends a fraction of it, and a busy
one reaches it while queueing at most about a quarter second at that rate, short
of a scene cut. Elsewhere it asks the browser for a constant bitrate.
Codec, resolution, framerate, and bitrate are tunable through
`el.video.config`, and `el.video.cut()` asks for an extra keyframe. A viewer
who joins once a group's deltas outweigh twice its keyframe gets a fresh one,
so `join` is only the longest a group runs. Through a moq-lite
relay, only the join that opens the relay's upstream subscription counts.
The broadcast declares the longest group among its renditions as the catalog's
`sync.interval` when it first lists one, which an HLS or DASH export cuts
its segments on. It stays fixed for the network broadcast, so raising
`join` later overruns that grid. Size,
bitrate, and framerate change in place, while a codec or audio format change
keeps the rendition's catalog ID under a fresh `track` name that viewers
follow through the catalog. For
simulcast, drop the element and register several encoders on a
`Publish.Broadcast`, as below.

Audio groups carry at least 100 ms by default, so a relay keeps one stream per
100 ms rather than one per codec frame; the frame that fills a group closes it.
`el.audio.config`'s `join` changes that minimum; a join shorter than a frame puts every
frame in its own group, and zero is refused. A longer join lets a
relay keep fewer streams, at the cost of coarser loss: a viewer that falls
behind skips a whole group. Frames still forward as they are encoded.
A reader that skips a superseded group at once (a zero `delay.max`, the default
subscription) loses a group whenever jitter delivers it to a relay together
with its successor; give that reader a `delay.max` of at least the path's jitter
rather than lengthening the join. In a room, `Local` takes the same knob as
`microphone.config.join` and `screen.audio.config.join`.

Timestamps are the page's media clock, `MediaClock.now()`, a `Duration` since
`@moq/clock`'s origin, so every source shares one timeline. The catalog's `sync.clock` maps it to
wall time. The media clock runs at the wall clock's rate, slewing toward it by at most 500 ppm and
jumping forward across a suspend, so camera and screen video wall times stay on UTC however long
the page publishes. Microphone audio counts its own samples, taking the same suspend jumps, and
resamples by up to 2000 ppm to keep that count on the media clock, so it stays within a frame of
its video over hours. A device clock further off than that drifts until the audio is 100 ms off,
then re-anchors, dropping what a fast clock ran ahead. A file is placed on the media clock where it starts, keeps its own spacing
after that, and jumps with a suspend. Stamp your own tracks (e.g. text cues) with
`MediaClock.now()` to stay in sync.

## Custom tracks

`broadcast.out.active` is the underlying `Moq.Broadcast.Producer`, so an application
can serve its own tracks alongside the media. It is recreated when the origin, name,
`enabled`, or `maxAge` changes, so acquire it from an effect and create each
track once per producer. Names under a rendition's ID, such as `video/1`, are
reserved for that rendition's replacement tracks. A replaced audio track keeps
carrying the capture until its subscribers move to the replacement, for at most
10 seconds. A track name always means
the same content, so a track re-created on the same producer throws on an append
that would reuse its sequences:

```ts
import * as Json from "@moq/json";
import * as Moq from "@moq/net";

signals.run((effect) => {
    const net = effect.get(broadcast.out.active);
    if (!net) return;

    // A live track always serves and keeps its newest group, so a late viewer
    // still replays the last value. Each value is stamped with when it was
    // written, so the track declares a timescale.
    const track = net.createTrack("meta.json", { timescale: Moq.Time.Timescale.MILLI });
    // Undefined while a live track already holds the name.
    if (!track) return;
    effect.cleanup(() => {
        track.finish();
        track.close();
    });

    const meta = new Json.Snapshot.Producer<Meta>({ track });
    meta.update(current, Moq.Time.Timestamp.now());
});
```

Advertise it in the catalog without touching the media sections. The schema
is loose, so cast to name your own section:

```ts
broadcast.catalog.mutate((catalog) => {
    (catalog as Catalog.Root & { metadata?: string[] }).metadata = ["meta.json"];
});
```

## Without the element

```ts
import * as Moq from "@moq/net";
import * as Publish from "@moq/publish";

// Shared with every other component pointed at the same relay; its origin holds
// the broadcasts, so they survive a reconnect.
const connection = new Moq.Connection({ url: new URL("https://relay.example.com/anon") });

const camera = new Publish.Source.Camera({ enabled: true });
const microphone = new Publish.Source.Microphone({ enabled: true });
const video = new Publish.Signals.Computed((effect) => effect.get(camera.out.source)?.video);
// The orientation turns a phone's landscape frames upright while it is held in portrait.
const capture = new Publish.Video.Capture({ source: video, orientation: camera.out.orientation });

const broadcast = new Publish.Broadcast({
    origin: connection.origin,
    enabled: true,
    name: Publish.Net.Path.from("alice.hang"),
    display: capture.out.display,
    rotation: capture.out.rotation,
});

// Video encodes while enabled. Audio buffers raw PCM until someone subscribes.
// Pass `onDemand: "off"` to the broadcast to encode both continuously.
new Publish.Video.Encoder("video/hd", { broadcast, capture, enabled: true });
new Publish.Video.Encoder("video/sd", { broadcast, capture, enabled: true, config: { maxScale: 0.25 } });
const audioSource = new Publish.Signals.Computed((effect) => effect.get(microphone.out.source)?.audio);
const audioCapture = new Publish.Audio.Capture({ source: audioSource });
new Publish.Audio.Encoder("audio", { broadcast, capture: audioCapture, enabled: true });
```

For a [custom preview](/lib/js/watch#custom-rendering),
`Publish.latestFrame(effect, capture.out.frames)` follows capture changes
and closes each borrowed picture when replaced or when the effect ends.

Standalone components start enabled unless you pass `enabled: false` (or a
signal). An enabled camera or microphone prompts for permission on
construction, and a screen source must be built inside the user gesture that
authorizes it. A screen source's `out.state` is `off`, `prompting`, `live`, or
`ended` with a reason (`stopped`, `dismissed`, or `error`); an ended share stays
ended until the next enable, which prompts again. Audio waits for the page's first click or keypress, since
browsers suspend Web Audio until then. Every input and output is a signal from
[`@moq/signals`](/lib/js/signals). A failed encoder exposes the cause through
`out.error` and disables only its rendition; siblings and the broadcast keep
running. It does not retry on demand or bandwidth changes, and enable cycles
that keep the same capture do not retry. A new capture source (such as the
track a camera or microphone reopens after a device swap), changed encoder settings, or
a replacement encoder recovers it. Recovery keeps the catalog ID and uses a
fresh `track` name. A new network broadcast (a rename or a `maxAge` change)
also starts the encoder over, under the catalog ID, with its advertised
maxima reset.

## Alternate audio and captions

Attach each language's audio source to its own capture and encoder. These
encoders share the broadcast from the previous example.

```ts
const english = new Publish.Audio.Capture({ source: englishTrack });
const spanish = new Publish.Audio.Capture({ source: spanishTrack });
new Publish.Audio.Encoder("audio/en", { broadcast, capture: english, config: { lang: "en" } });
new Publish.Audio.Encoder("audio/es", { broadcast, capture: spanish, config: { lang: "es-419" } });
```

Register a text rendition and write cues on the same media clock. This example
writes a UTF-8 cue on each new track. An empty cue clears the displayed text.

```ts
const captions = broadcast.text("captions/en");
captions.config.set({ format: "utf8", role: "caption", lang: "en", container: { kind: "legacy" } });
const cues = new Publish.Signals.Effect();
cues.run((effect) => {
    const track = effect.get(captions.track);
    if (!track) return;
    const legacy = Publish.Hang.Container.Legacy;
    const producer = new legacy.Producer(track, new legacy.Format("data"));
    producer.encode(new TextEncoder().encode("Welcome"), Publish.MediaClock.now(), true);
    producer.cut();
});
```

## Strict CSP

The audio worklet and the capture worker load from `blob:` URLs by default, so
a CSP must allow `blob:` in `script-src` and `worker-src`. Otherwise, copy
`node_modules/@moq/publish/assets/*` into a directory your origin serves and
point the package at it before capture starts:

```ts
import * as Publish from "@moq/publish";

Publish.assets("/moq/");
```

The URL must end with `/` and have no query or fragment. Copy the files again
on every upgrade: they change with the package. `@moq/room` publishes through `@moq/publish`, so this one
call covers it.

A browser without `AudioEncoder` encodes Opus through the libav polyfill, which
loads its worker and WebAssembly from the same directory (they are among
`assets/*`), so also allow `'wasm-unsafe-eval'` in `script-src`.
