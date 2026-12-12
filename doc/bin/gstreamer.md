---
title: GStreamer Plugin
description: moqsink and moqsrc elements
---

# GStreamer Plugin

Two elements: **moqsink** publishes a pipeline to a relay, **moqsrc**
subscribes to a broadcast and exposes one source pad per rendition.

```bash
# Inspect (Nix bundles the plugin with gst-launch)
nix shell github:moq-dev/moq/release#moq-gst --command gst-inspect-1.0 moq

# Play the public test broadcast
nix shell github:moq-dev/moq/release#moq-gst --command gst-launch-1.0 -e \
  moqsrc name=s url=https://cdn.moq.dev/demo broadcast=bbb.hang \
  s.video_0 ! queue ! decodebin3 ! videoconvert ! autovideosink \
  s.audio_0 ! queue ! decodebin3 ! audioconvert ! autoaudiosink

# Publish a test pattern
gst-launch-1.0 -e videotestsrc is-live=true ! x264enc tune=zerolatency ! h264parse \
  ! video/x-h264,stream-format=byte-stream,alignment=au ! mux.sink_0 \
  moqsink name=mux url=https://cdn.moq.dev/anon broadcast=<your-name>.hang
```

Install via `apt install gstreamer1.0-moq` or `dnf install gstreamer1-moq`
([Install](/setup/install)). With Homebrew, run `brew install moq-dev/tap/moq-gst`
and add `$(brew --prefix moq-gst)/lib/gstreamer-1.0` to `GST_PLUGIN_PATH_1_0`.
For a source build, run `cargo build -p moq-gst` and point
`GST_PLUGIN_PATH_1_0` at the output. `http://` URLs pin the relay's
certificate fingerprint automatically, so local development needs no TLS setup.
That scheme is for localhost only: the fingerprint is fetched unauthenticated
and the WebSocket fallback runs as cleartext `ws://`, so use `https://` for
anything else.

## moqsink

| Codec | Caps |
| --- | --- |
| H.264, H.265, AV1, VP8, VP9 | `video/x-h264`, `video/x-h265`, `video/x-av1`, `video/x-vp8`, `video/x-vp9` |
| AAC, MP3, Opus | `audio/mpeg`, `audio/x-opus` |
| Captions | `text/x-raw` (one WebVTT cue per buffer, PTS is the cue start and the buffer duration its end) |
| Opaque data | `application/octet-stream` (raw bytes on a named track, one group per buffer) |

`audio/x-opus` is published from the caps' OpusHead. A `streamheader` is that
head, including pre-skip and gain, and it wins when present. Otherwise mono
and stereo use a family 0 head, and three to eight channels need
`channel-mapping-family`, `stream-count`, `coupled-count`, and
`channel-mapping`. Caps that omit that mapping, or that contradict the header,
are refused. `opusenc` supplies both, so a 5.1 encode plays as six channels.
Opus buffers are read the way `opusenc` and `moqsrc` stamp them: at the time
their first kept sample plays, with `GstAudioClippingMeta` clipping the
pre-skip. Each is published the pre-skip, less its own clipping, later, since
a frame timestamp counts the pre-skip.

A `text/x-raw` pad is how captions get in: ffmpeg cannot mux a subtitle track
into fragmented MP4, so `moq import fmp4` can't carry one, while a demuxer that
resolves timed text (`qtdemux` on a 3GPP timed-text track) can feed the pad
directly. A cue with no duration is dropped rather than left on screen.

Audio packets share groups of at least 100 ms, one QUIC stream each, while forwarding as they arrive.
Each `sink_%u` request pad is one track. Pad properties: `track` names it
(default: after the codec), `container=loc` publishes it as
[LOC](/concept/standard#loc) instead of the legacy hang container, and
`track-status`/`track-error` report its lifecycle. `track-demand` reports
`wanted` and the wanted `group` once viewers can find the track; watch its
property notification to gate an upstream encoder explicitly. A media or
caption track is found through the catalog, so its demand stays null until a
published catalog lists it, which takes a timed buffer and any in-band codec
config. Keep encoding while demand is null, then follow `wanted`. The same
applies to a `<track>/<n>` replacement (below), and demand is null again after
the pad's EOS or a failure. An `application/octet-stream` track has no catalog
entry, so its subscribers name it directly and its demand is reported as soon
as the pad negotiates. Setting
`bandwidth-ceiling` to that encoder's maximum bits per second also reserves a
fair share of the connection estimate. The same structure then reports
`probed` and `grant-bps`; an absent grant means hold the current rate, while a
present zero is a real zero grant. Follow a grant only while `probed` is true.
Update `bandwidth-ceiling` if a live encoder renegotiates its maximum; setting it
to zero releases the reservation while continuing to observe demand. The sink
never starts, stops, or retunes an encoder itself. Zero (the default) observes
demand without taking a reservation. Demand-gated encoding has no past media
for FETCH or a late subscriber, so it is an application choice rather than the
default.

Caps that only change what the bitstream already carries (a video resolution)
keep the track live. A publication never publishes a track name it ended again: new
codec config, a pad requested again, or a pad's stream resumed after its EOS while
siblings keep the publication open publishes as `<track>/<n>`, which `track` reads
back. A publication started after the whole one ended (below) reuses the configured
names. Element properties:
`url`, `broadcast`, `linger`, `cache-expiry`, `connect-version`,
`connect-websocket-enabled`, `connect-tls-insecure`, `connect-idle-timeout`,
`quic-keylog`, `quic-ping-interval`, and read-only `status`, `connected`, `moq-version`, and
`estimated-send-rate`, `estimated-recv-rate`, `connection-stats`, and
`sessions`. Once the relay has accepted a session (on moq-lite 03/04, which never answer, once
one has stayed up for a second), the sink reconnects for as long as
the pipeline runs, whatever ends each session. Before then it reports `failed` and posts an
error instead of retrying: a first connect that reaches no relay, or a session the relay
refuses, such as for a rejected token.
Both elements accept the same connection properties. `connect-version` is a
comma-separated list, matching the CLI's repeatable `--connect-version`.
Unknown versions fail startup. Set `connect-idle-timeout=10s` or another duration
with a unit to use the same idle timeout for QUIC and WebSocket. Use `connect-idle-timeout=none`
to disable the local timeout. Omit the property to use the transport defaults
(10 s for QUIC, 30 s for WebSocket). GObject reads it back as a string or null.
`quic-ping-interval` is in milliseconds. Zero or unset derives the interval
from the idle timeout and reads back as zero.
Each run from `READY` publishes under a fresh
[identity](/concept/moq-lite#publisher-identities), so viewers switch to a
restarted pipeline at once instead of stalling on the old one; reconnects
within a run keep it. Each publication a flush or new stream starts after EOS
(below) also gets a fresh identity. The first catalog waits for a timed buffer
to place the shared wall clock and for every requested pad to negotiate its
rendition, including any codec config carried in its first buffers. A linked pad
that never negotiates holds back the whole catalog until
it is released, reaches EOS, or fails; a flush or new stream after that EOS
holds it back again. Opaque data pads are not listed. Later
catalog updates do not wait for newly requested pads.

Once every pad reaches EOS, the sink keeps the finished broadcast announced
for `linger` milliseconds (default 30000), so a subscriber that arrives late
still gets the tail, then closes it and posts EOS. `linger=0` closes it at once,
and stopping the pipeline (`READY` or `NULL`) during the wait closes it early.

A flush or a new stream after that EOS, such as a seek back into a finished
file, starts a new publication without leaving `PLAYING`: the sink closes the
finished broadcast (cutting its linger short, so its EOS is never posted if it
was still pending) and publishes a fresh one under a new identity, with its own
catalog, its own EOS once every pad ends again, and track names that start
afresh. A resumed pad builds from any caps it sends before its next segment,
or else from its sticky caps. The first catalog waits for every pad that was
flushing; a pad that never resumes counts as ended. A pad's `track-status` and
`track-error` reset as it joins. A flush that resets running time, as a
flushing seek does, restarts the new publication's clock at the flush, and the
sink posts `reset-time` so a pipeline paused across the seek resumes from
there too. Without
a flush or a new stream, buffers after EOS are refused with `EOS`.

Every group the sink publishes stays in its cache until nobody has read it for
`cache-expiry` milliseconds (default 30000, the idle window of any origin and
the relay's `--cache-duration` default), whether or not anyone subscribes. Each
track's newest group is always kept, so a new subscriber still starts at once.
A publisher with many always-on pads can lower it to bound the memory each
holds. It takes 100 to 600000; the cache rounds a window up to its 100 ms tick.

All pads share one media timeline on one wall clock. The first timed buffer places
it using UNIX or NTP reference timestamp metadata; other clock domains use the
pipeline running time and local wall clock. Delayed buffers keep their media
time. Pauses and flushes keep this mapping; a new run or a publication restarted
after EOS chooses a new one.

`connection-stats` is null while disconnected. While connected it is a
structure of the transport counters the active backend has (RTT, send and
receive estimates, bytes, packets, loss). Missing ones are omitted rather than
reported as zero. Poll it for the current values; property notification marks
connect and disconnect.

`sessions` is the cumulative connect and disconnect counts for this element,
in the same shape as the relay's sessions track. One read returns both from
the same instant, so their difference is 1 while connected. Unlike `status`, a
drop you did not poll still moves both counters.

The catalog `delay` of each pad is the least its buffers' timestamps trail ones
the other pads already pushed over a second of media, so players buffer for an
encoder that delivers behind the others. Lateness only some buffers have, such as B-frame reorder, is
left to the player's own measurement. Arrival time is never measured, so file,
demuxed, and network media advertise the same values as a live encoder.

After a pause, flush, or changed TIME segment, the pad stops holding the others
back until its next buffer, and values already published remain. Resumed
timestamps must continue forward on the broadcast media clock.

A video pad joining mid-GOP drops delta frames until its first keyframe. If a
source rewinds below the producer's live edge without signalling a break, the
pad drops that frame and waits for a keyframe at or beyond the live edge. It
keeps the rendition alive and preserves the media timeline; it does not shift
rewound timestamps forward.

## moqsrc

Pads are named by kind and appear as the catalog announces renditions:
`video_0`, `video_1`, `audio_0`. A rendition referencing another broadcast reads
that broadcast on the same connection and follows its announcements the same way. Link the pad you want by name; the terse
`moqsrc ! decodebin3` form links only the first pad offered, which may be
audio. `moqsrc` follows the broadcast's announcements: when the publisher
restarts, it switches to the new broadcast on the same pads, kept by rendition
name, so a pipeline linked by name keeps playing. A format change keeps its pad
too, with new caps downstream must accept. The new run's first catalog must list
every returning rendition; one it omits gets EOS instead of keeping its old pad.
Within each run, the first media frame fixes one timestamp reference and segment
base for every pad. Audio and video keep their relative broadcast timing, even
when their tracks use different timescales or arrive at different times. Frames
before that reference keep an earlier PTS for downstream to clip. Opus packets
covering the OpusHead pre-skip carry `GstAudioClippingMeta` for it, and each
Opus packet that keeps samples is stamped where the first one plays, so `opusdec`
drops the priming samples and the audio lines up with video. A new broadcast
chooses a fresh reference on the same pads; playback does not require a wall clock.
A rendition that leaves the catalog
gets EOS once its track ends. A broadcast that ends or loses its publisher holds
its pads without EOS until it is announced again, so the pipeline does not end
on its own. Losing the relay connection also holds the pads: `moqsrc` redials
without a retry deadline and resumes when the broadcast returns. A first connect
that reaches no relay posts an error rather than retrying, as does a first
connection the relay refuses, or a session it closes before accepting it (on
moq-lite 03/04, which never answer, before it has stayed up for a second). Once playback has begun, a session the relay closes is
redialed, whatever its code, and a refused redial is retried like any other
failure. A refused path or catalog, malformed input or catalog, or a catalog its
publisher ended with an application code posts an error. A media track its
publisher ended with an application code logs a warning and leaves its pad idle;
it posts no error. Properties: `url`,
`broadcast`, `max-delay`, `connect-version` (comma-separated protocol versions to offer, most
preferred first; every stable version by default), `connect-tls-insecure`,
`connect-idle-timeout`, `quic-ping-interval`, and `quic-keylog`.

`max-delay` is how many milliseconds (default 1000) a group may trail the live
edge before every pad skips it. Raise it to ride out a stalled pipeline or a
congested link without gaps, at the cost of falling further behind live first. The
publisher's max-age caps it.

Debug with `GST_DEBUG=*:4` for GStreamer and `RUST_LOG=debug` for the plugin.
To decrypt a capture, set `quic-keylog=true` on either element along with
`SSLKEYLOGFILE`; the variable alone writes nothing, and the flag without it fails
the start. Existing Unix log files must be private (mode 0600); files accessible to group or others are refused.

`moqsrc` creates source pads only for enabled renditions. Disabling a rendition stops its media and ends its pad with EOS; enabling it again adds a new pad, which starts at the live edge like any added rendition. Removing a rendition drains its track and ends its pad.
