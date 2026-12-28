# [M] Start a lazy HLS encoder only when a player fetches media

## Goal

Listing an included HLS rendition starts no encoder: the master and media playlists, blocking reloads and rendition reports come from group timing alone, low-latency parts included. The first init, segment or part a player fetches starts it. It is released when an init response ends, or 5 seconds after the last segment or part download.

A path where some hop speaks lite-07 or older still starts the encoder, since those need exact frame sizes.

Non-goals: the encoder's own linger; a new catalog field or timeline track.

## Plan

Replaces [#12405](https://github.com/moq-dev/moq/pull/12405). Its [last head](https://github.com/moq-dev/moq/commit/67ae48385a8634f06823a586ec5fc89c956295a4) is a reference for the holds and their tests, not a base.

Decided 2026-12-17 (maintainer, on [#12405](https://github.com/moq-dev/moq/pull/12405)):

- ✅ Two subscriptions per include. A playlist response follows group timing for 20 seconds. A segment or part download holds payload for the response plus 5 seconds. Playlist and init requests never renew the payload hold. The catalog stays at least 30 seconds.
- ✅ The init URL names the rendition and publisher run, so it is listed before the codec parameters exist.
- ✅ Segments, sequence numbers and track identity survive both holds ending.

Decided 2026-12-24 (maintainer): ✅ build it in 0.23, and list parts before they are encoded (rejected: keeping the draft open; shortening the 20-second hold in 0.22.x).

Decided 2026-12-24 (maintainer, on [#13606](https://github.com/moq-dev/moq/pull/13606)): ✅ a transcoded rendition's timing may repeat its source's frame times, so it lists low-latency parts before anything is encoded (rejected: whole segments until someone plays it).

- **Timing:** a rung's timing repeats its source's group starts, frame times and ends (see [lite-08](/quest/0.23/kixel-net/lite-08-and-defaults.md)). They say how far the source has got, which closes each [window](/quest/0.23/hls-part-windows.md) at once, for audio, B-frames, frame rate caps and encoders that drop frames alike.
- **Skipped groups:** an audio encoder skips a source group too short to fill a packet, and its sound goes into the next group. Cut a group the rung declares skipped as empty, instead of failing the segment as today.
- **Held responses:** answer a listed part once it is encoded. After three target durations, the bound a blocking reload already has, answer 503. The spec wants listed media available at once; this breaks that on purpose. In the same test as the part windows, hls.js and the iPhone both started cleanly behind a 6 second encoder start, and behind 12 seconds hls.js timed out once and recovered.
- **Refusals:** if a listed part's group is aborted, answer 503 while no part of that group has gone out, since a later fetch can encode it whole. Once one has, answer the rest with an empty body: a second encode's frames don't follow the first's. A listed window the encoder left without a frame gets an empty body too. Both players recover from one.
- **Init:** its request holds payload for its own response only. Its URL also carries the rendition's config tag, since a reconfigured rendition keeps its name and run.
- **Resizes:** never read payload to look for one before the catalog shows it. Check the size when media is fetched, and answer 503 for media that doesn't match its init. Once the catalog changes the size of the same track, read keyframes back from the newest group to find where it starts, and hand over there as today. Resized media already listed under the old init gets an empty body. A rung never changes size under one name, so this starts no transcoder.
- **CMAF includes** list whole segments, since their timing doesn't show the samples.

### Done when

- With the clock paused, a lite-08 include whose encoder counts payload demand sees none from a master, a playlist, 60 seconds of blocking reloads, or a rendition report. The first part fetch starts it, and it is released 5 seconds after the response ends or is cancelled. An init fetch alone starts it, and it is released when that response ends or is cancelled. The probe in [this comment](https://github.com/moq-dev/moq/pull/12405#issuecomment-8032471016) is a start.
- A playlist lists the same parts before, during and after the encoder runs.
- An AAC rung of a source with one 20 ms Opus packet per group plays every segment and part.
- Reloads after both holds end keep every URL, sequence number and byte, including across a replaced track and a long gap.
- `just test hls-player` plays a lazy rung with hls.js defaults, from a cold start and across a quality switch, without a stall. Safari on the iPhone does the same.
- `doc/bin/hls.md` and `rs/moq-hls/MIGRATE.md` describe the new holds and URLs.

Public API: none beyond the part windows. Wire: none beyond lite-08.

## Required

- [List HLS parts as fixed time windows](/quest/0.23/hls-part-windows.md) - lists and cuts parts without reading payload
- [Add moq-lite-08-wip](/quest/0.23/kixel-net/lite-08-and-defaults.md) - timing-only metadata and the transcoder that serves it

## Closes

- [#12403](https://github.com/moq-dev/moq/issues/12403)

## Related

- [Name an HLS include by a short hash](/quest/0.23/hls-include-hash.md) - also changes include URLs
