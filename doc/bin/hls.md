---
title: HLS
description: Serve a broadcast as HLS or DASH, or import an HLS playlist
---

# HLS

`moq export hls` serves a MoQ broadcast as HLS and DASH over HTTP for players
that can't speak MoQ, records it as HLS files, or both. `moq import hls` pulls
a remote HLS master or media playlist into a broadcast.

```bash
# Publish, then serve. Players open
# http://localhost:8089/my-stream.hang/master.m3u8 (or manifest.mpd for DASH)
ffmpeg -re -i input.mp4 -c copy -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000 - | moq --connect https://relay.example.com/anon --broadcast my-stream.hang import fmp4
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export hls --hls-listen '[::]:8089'

# Record into ./recording, ending once the broadcast finishes
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export hls --output ./recording

# Import
moq --connect https://relay.example.com/anon --broadcast my-stream.hang import hls https://example.com/live/master.m3u8
```

The CLI serves the one `--broadcast` it was given, at
`/{broadcast}/master.m3u8` and `/{broadcast}/manifest.mpd`.

Export reads one catalog per broadcast, its includes too: the
[MSF](/concept/standard#msf) catalog for a name ending in `.msf`, else the
hang catalog. `export --catalog-format hang|msf hls` (or `moq_hls::export::Config::catalog_format`)
picks one for every broadcast instead. The other catalog is never read, even
when the chosen one is missing.

Import takes a master playlist's H.264, HEVC, AV1, or VP9 variants in fMP4
segments, one codec family per broadcast: H.264 when the master offers it, else
AV1, then VP9, then HEVC. It fetches every audio playlist in the top variant's
audio group and takes any muxed audio from that variant once. The live HLS
server lists each language and display name in its master playlist. It picks
the default audio by catalog quality within each codec group, so the default
language can differ from the source's.

Import joins a few segments behind the live edge and follows every rendition
until `EXT-X-ENDLIST`. It keeps the finished broadcast up for `--linger`
(see [retention](/bin/cli#retention-and-latency)). A playlist that has already
ended, such as a VOD recording, is refused with an error rather than imported.
A segment that fails to decode ends the import with an error rather than being
retried. An `EXT-X-DISCONTINUITY` keeps the source's timestamps, and timestamp
resets are not supported: if a rendition's timestamps go backwards under the same
`EXT-X-MAP`, such as an encoder restart, that segment fails to decode. Import the
restarted source as a new broadcast. Import fetches only from the playlist's origin
(scheme, host, and port): a reference or redirect to another origin, such as a
separate CDN host, fails the import. An `EXT-X-BYTERANGE` segment needs an
origin that honors HTTP `Range`: any answer but a `206` for exactly the
requested bytes fails the segment.

## How export works

Export reads each rendition's media track and numbers its groups into HLS
segments on a grid the catalog's [join interval](/concept/hang#catalog)
fixes. A segment is the smallest whole multiple of `sync.interval` that
is at least a second long, so a 2 s GOP gives 2 s segments, an audio-only
broadcast's 100 ms groups pack into 1 s ones, and a 300 ms interval gives
1.2 s ones. The grid draws a line at every multiple of that length in
presentation time.
A segment request reads the groups it covers and transmuxes them to CMAF.
Each segment is a run of CMAF fragments, its parts, back to back: the
segment length splits into the fewest equal steps of at most 500 ms (four
500 ms steps for a 2 s segment, three 400 ms ones for 1.2 s), and a part ends
after the first sample whose duration brings it to a step (audio renditions
also cut parts at group boundaries, so 100 ms audio groups map one group per
part while longer groups still cut at the step). A frame rate too
low for the step lengthens a part to whole frames: at 5 fps, 500 ms steps cut
600 ms parts. Each sample is timed once, as soon as the frames after it allow,
and never revised, so a part goes out as soon as the next frame arrives; video
that may reorder without declaring its depth waits one frame more.
On timed tracks, one subscription names the first and last group by time.
On untimed tracks, the exporter selects that span locally by sequence.
Media is never transcoded, so the player must support the publisher's codecs.

What that means for you:

- **The publisher declares the interval.** Only a broadcast whose catalog carries `sync.interval` gets playlists. Rust publishers built on `moq-mux` (the CLI, the RTMP, SRT, and WebRTC gateways, and the native bindings) declare it: an encoder that knows its GOP passes it as a hint, declared in the first catalog when every track reserved together has one, and an ingest without one measures each track over its first second or group, whichever is longer, then declares the longest. `@moq/publish` declares its encoders' `join`. A `moq-transcode` derivative declares its source's, since its rungs cut where the source does. An MSF catalog declares it through each track's `maxGroupDuration`: the interval is the longest one, rounded up to a whole millisecond as a hang catalog carries it, once every audio and video track it exports (those in a packaging it supports) declares a positive one, and absent otherwise. `moq-mux` publishers write no `maxGroupDuration`, so export a dual-catalog `moq-mux` broadcast named `*.msf` with `export --catalog-format hang hls` (or `Config::catalog_format = Some(CatalogFormat::Hang)`). A single-writer or VOD export built on the `moq-hls` library can set `export::Config::fallback_interval` to number segments on that grid while the catalog declares none. The first grid it numbers a rendition on, declared or fallback, is kept for the broadcast, whatever the catalog declares later, so a publisher that measures its interval after listing its media gets the fallback: match it to the source's GOP. Leave it unset when several edges serve one broadcast, so they agree on segment numbers.
- **Every rendition shares the grid.** A group spans from its start timestamp to the next group's. A group starting on a grid line, or at most a sixteenth of a segment after one, belongs to that line, so a keyframe landing a frame late, or the 2,002 ms GOP of a 29.97 fps stream on a 2 s grid, still starts its segment instead of leaving a gap of a few milliseconds. Any other group belongs to the next line if it contains it, else to the line it starts after. Segment N therefore starts at the group containing N times the segment length, or just after it, every rendition numbers its segments alike, and each cuts its boundaries at its own keyframes. A GOP steadily longer than the declared interval still drifts a whole segment ahead now and then, which lists one gap, as long as the slack, each time it does. A grid line no group starts a segment at, because a GOP ran past it or the content paused, is listed as an `EXT-X-GAP` so the numbering never skips: on a 2 s grid, a GOP from 0 to 7 s is segment 0, segments 1 and 2 are gaps, and the next GOP starts segment 3. Timestamps that go back start a discontinuity on that rendition alone; `EXT-X-PROGRAM-DATE-TIME`, written after every discontinuity when the catalog has a clock, lets players resync.
- **Include media starts on selection.** The HTTP multivariant playlist reads each root `include` entry's catalog and lists its audio and video beside the broadcast's own. An include shares the broadcast's timeline: its renditions are segmented on the broadcast's join interval and clock, whatever its own catalog declares, so publish it on the same timestamps. One not yet routed is listed once its broadcast is announced. Reading its catalog starts no encoding: only a request to one of its rendition URLs subscribes to that rendition's media. Demand lasts through active responses and, after the last one finishes, for three target durations or the playlist window plus one target duration, whichever is longer (20 s by default); a later request starts it again. The broadcast's own renditions stay subscribed. A segment is servable for as long as the relay's [cache](/bin/relay/config#cache) retains it. Keep `--window` (the playlist length, default 16 s) within that retention and within the media's max age (30 s by default), after which a superseded segment's groups are stale.
- **Live joins cost the window.** The exporter subscribes up to 30 s behind the live edge and lists at most 256 segments. A cold moq-lite 05 route starts at the latest group. One joining partway through a segment lists nothing before the first segment it sees start.
- **Untimed copies use container timestamps.** When a hop uses moq-lite 05 or 06, the exporter takes media time from the container, such as Legacy hang or CMAF. An untimed read can widen the shared upstream subscription to retained history. A container that relies on MoQ frame timestamps needs timed tracks on every hop.
- **Segments are timed by the grid.** A segment is listed once its last group has ended and a later one starts, that group's moq-lite-07 `GROUP_END` reaches the next line, or the track ends, so a pause after a GOP ending on a line holds nothing back. A CMAF passthrough import declares a group's `GROUP_END` at its last sample's end only once the next group starts or the track ends, so its segment lists then, and across a pause its DASH `S@d` stops at that end. On a timed track a group left open holds its segment until the exporter gives it up (30 s, or the track's max age when shorter); an untimed copy lists it once a later one starts. A GOP that starts off a line is placed as soon as one of its frames passes the next line, without waiting for the next keyframe, so the segment before it lists then. A segment's `EXTINF` normally runs from its first group or its grid line, whichever comes first, to the start of the next segment. If a `GROUP_END` or discontinuity marker places the end more than a sixteenth of a segment past that boundary and the full segment fits the target duration, the listing extends to that end. A later keyframe alone can also mean a pause, so it leaves the grid timing in place. Only uncovered time counts toward later slots. On a 2 s grid, a 3 s GOP followed by continuous media can leave a numbered gap of zero duration. Live and growing recorded playlists publish that gap with the following segment so players never start on it. Longer overruns that exceed the target keep grid timing, which can understate the media duration and overstate the following gaps. `EXT-X-PROGRAM-DATE-TIME` and DASH segment timestamps follow actual sample times.
- **The target duration is twice the segment.** Every media playlist keeps one `EXT-X-TARGETDURATION` while its rendition stays in the catalog, even across a reconfigure: twice the segment length, rounded up to whole seconds (twice the interval for a GOP of a second or more, 2 s for 100 ms audio groups), since the GOP containing a grid line starts at most one interval before it, and a gap ends under two segment lengths after its line. Only a final GOP longer than that is listed past it, against RFC 8216's rule: hls.js plays it, but Apple's `mediastreamvalidator` flags it, so keep keyframe intervals within the declared interval.
- **A reconfigure keeps the playlist.** A rendition whose decoder config changes (its resolution, say) keeps its media playlist: the segments already listed stay, under the init they were muxed for, and the new config's segments follow behind an `EXT-X-DISCONTINUITY` and a new `EXT-X-MAP`, as RFC 8216 requires. The old config's segments end at the keyframe declaring the new size, even when that group reaches the export before the catalog update. A resize that opens a segment lists that segment under the new init. One partway through a segment cuts the old config's last segment short there, and the new config lists from the next segment, so the media between them is never listed. The segment cut short is listed under a URL of its own: the parts already cut stay reachable by range at its first URL for the playlist window, while only the new URL serves it whole. The DASH manifest lists only the new config's segments.
- **`BANDWIDTH` is the catalog's bitrate.** The multivariant `BANDWIDTH` and DASH `bandwidth` of a rendition are its catalog `bitrate`. One that declares none, such as a transcoder's copy of its source, is advertised at what its coded size typically costs (about 6 Mb/s for 1080p30 H.264), else 2 Mb/s for video and 128 kb/s for audio, and never below the peak rate of the segments that edge has served, so a source sending past its size's cost is advertised at what it sends to players that load the playlist once it has served some.
- **Disabled renditions are hidden.** A rendition the catalog marks `enabled: false` leaves the multivariant playlist and DASH manifest until it re-enables. Its media playlist keeps serving, so a player already on it is not ended with `EXT-X-ENDLIST`.
- **URLs name the stream.** Every URL the multivariant playlist and DASH manifest list sits under `@<token>`, a short hash of the stream's identity and whether its session minted it, so every edge and every reload derive the same URLs and a CDN in front of export caches them. A restarted publisher gets URLs of its own, whose numbering starts over. The multivariant playlist and manifest switch at once. The old playlists end at the last segments listed before the switch, even if the old publisher keeps sending. Once it disconnects and export releases its identity, those URLs return HTTP 404. Reload the multivariant playlist to reach the replacement. A stream that reached export over moq-transport has an identity its session minted, so only that export serves its URLs. A segment URL also names the rules that cut its bytes (`r7-` opening its tag), so a URL from an export cutting by other rules answers HTTP 404 at once, while one this export has yet to index waits up to 5 s for it.
- **Only cached media survives a disconnect.** Export can list timed segments from metadata alone. Loading a media playlist does not fetch those segments. After a remote publisher disconnects, a listed segment missing from the cache returns HTTP 404 with `Cache-Control: no-store`. The last stream's URLs linger even if the publisher closed its tracks first. Unless a recording holds the broadcast, export stops following it after the playlist window plus 30 seconds without requests. The next request follows it afresh. A refused request answers a short plain-text reason, such as `publisher identity not live` for a URL whose stream no longer serves, on which a player should reload the multivariant playlist.
- **Concurrent requests share work.** Requests for one segment that overlap share one fetch from the relay and one repackaging, and a segment request that reaches an export still indexing the broadcast waits briefly for it rather than answering 404.
- **Segments stream while they are cut.** Once export has seen a segment start, a request for it answers before the segment is listed; one export joined partway through answers 404 until it is listed. A plain `GET` answers `200` chunked, sending each part as it is cut, so a CDN fills the segment once at part latency. A cold server answers once the requested rendition is known, without waiting for any segment to be listed. A `Range` request answers `206` once the parts holding its bytes are cut: `bytes=a-b` waits for byte `b` or the segment's end, and `bytes=a-` answers the part holding byte `a`. A request repeating `Range` answers as a plain `GET`. Until the segment finishes, `Content-Range` gives its length as `*`. A listed segment answers whole with its length, or the bytes a range asks for, or `416` for a start past its end. A reconfigure, takeover, or new generation that cuts a growing segment short fails its response mid-body rather than ending it, so no cache keeps the truncated bytes as the segment. Safari (AVPlayer) fetches a preload hint at a segment's start with a plain `GET` and plays from the stream; a hint partway through a segment it asks as `bytes=a-9007199254740991`, which waits for the segment to finish. It rejects a `200` answering a range.
- **Only a clean finish ends a playlist.** `EXT-X-ENDLIST` and a `static` DASH manifest mean the media tracks finished, or, on a replaced stream's media playlists, that another publisher took the broadcast over. A rendition whose media track fails instead, such as a publisher dropping its session, answers HTTP 500 with `Cache-Control: no-store`, so a truncated recording never looks complete, and leaves the multivariant playlist and DASH manifest so players switch to a sibling. With none left, the DASH manifest answers the error too.

Include URLs nest under the served broadcast's (see
[`Include`](https://docs.rs/moq-hls/latest/moq_hls/export/struct.Include.html)), so
access middleware sees the parent broadcast's path, while the server resolves each
[include](/draft/moq-hang#include) through its own scoped origin and leaves out
one it may not read. They follow include restarts;
an unavailable include leaves the multivariant playlist until it returns. DASH and
`--output` include only the broadcast's own renditions; record an include as its own
broadcast.

A [broadcast archive](/concept/archives) is served the same
way, with no second stored copy: record a broadcast, republish it, and export
the republished broadcast. Through this project's publishers and relays,
recording needs moq-lite 07, the default, on every network hop for track
discovery; see [Archives](/concept/archives#discover-and-record).

```bash
moq --connect https://relay.example.com/anon --broadcast event export archive s3://recordings
moq --connect https://relay.example.com/anon --broadcast event-replay.hang import archive s3://recordings/event/@<token>
moq --connect https://relay.example.com/anon --broadcast event-replay.hang export hls --hls-listen '[::]:8089'
```

The archived catalog and media replay as recorded, so the export lists the same
window as a live broadcast.

## Record

`--output <dir>` writes `master.m3u8` and each rendition's
`{video,audio}/{name}/media.m3u8`, init, and `.m4s` segments into an empty or
absent directory as each segment completes. Recording alone binds no HTTP port;
add `--hls-listen` to serve and record from one stage, in which case serving goes on
after the recording completes.

The recording starts at the oldest segment in the `--window` whose media the
source still serves, and gets
`EXT-X-ENDLIST` only once the broadcast finishes cleanly or another publisher
takes it over, in which case it ends with the segments listed before the
takeover. If the publisher drops out, its timestamps go back, or a segment
can't be fetched once recording has begun, the export exits with an error and
leaves the playlists unended. A rendition whose decoder is reconfigured keeps one playlist,
switching to a new init at an `EXT-X-DISCONTINUITY` in that playlist, so the
whole recording stays playable from its master playlist. Each playlist's
`EXT-X-TARGETDURATION` is the one the export serves for that rendition when the recording first sees it (see the
target duration rule above), and never changes, even if the rendition is
removed and re-added with another target, which logs a warning. A GOP longer
than the target is still recorded, with a warning, so keep keyframe intervals
within the declared interval.

`--hls-tls-cert`/`--hls-tls-key` or `--hls-tls-generate` serve HTTPS,
and `--cors-origin` opens it to browsers. HLS TLS reads `MOQ_HLS_TLS_*`;
`MOQ_LISTEN_TLS_*` configures only the MoQ listener. See `moq export hls --help`.

## Import

Import handles classic HLS; LL-HLS parts are not implemented. It publishes the
playlist's own media times, and anchors the catalog clock on the first imported
segment. Each fMP4 segment is split into one frame per sample; `--cmaf`
publishes each fragment whole as CMAF instead, keeping its exact sample timing.

The library, including the recorder cursors for mirroring a broadcast to
storage, is [`moq-hls`](https://docs.rs/moq-hls).
