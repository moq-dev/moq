---
title: moq-cli
description: The moq media router, for publishing, playing, converting, and gatewaying
---

# moq-cli

`moq` is a media router. One process connects to a relay (or hosts sessions
itself) and moves media into MoQ from a source, out of MoQ to a sink, or plays
it locally. On macOS or Linux, install it with
`curl -fsSL https://moq.sh | sh`, or use cargo, brew, apt, dnf, winget, or
Docker; see [Install](/setup/install).

Its cryptography comes from [rind](https://github.com/kixel-ai/rind), which
runs on any x86\_64 CPU and on any aarch64 CPU with NEON, including a Raspberry
Pi 4, CM4, or Zero 2 W on a 64-bit OS. On a CPU missing a feature rind needs,
`moq` exits at startup naming it. A board running a 32-bit OS, such as a
Raspberry Pi 2 or later on 32-bit Raspberry Pi OS, takes the
`armv7-unknown-linux-gnueabihf` release, which `moq.sh` and apt (`armhf`)
install. It needs an ARMv7 CPU, so not a Pi 1, Zero, or Zero W.

## What it does

| Verb | Endpoint | |
| --- | --- | --- |
| `import` | `ts`, `fmp4`, `mp4`, `flv`, `h264` | Read a container from stdin (usually FFmpeg). |
| `import` | `capture` | Capture a camera, display, window, or app plus a microphone, or pace Y4M and WAV files, and encode natively. |
| `import` | `hls <url>` | Follow a remote live HLS playlist. |
| `import` | `rtmp`, `srt`, `webrtc` | Accept pushes (`--listen`) or pull from a remote (`--connect`). |
| `import` | `rtsp --connect <url>` | Pull an IP camera's stream. |
| `import` | `archive <url>` | Replay a recording from an object store. |
| `export` | `fmp4`, `mkv`, `ts`, `flv`, `h264`, `h265` | Write a container to stdout. |
| `export` | `mp4 --output <file>` | Record a regular MP4 that stays playable if the recording is cut short. |
| `export` | `hls --hls-listen`, `hls --output <dir>` | Serve the broadcast as HLS over HTTP, record it to a directory, or both. |
| `export` | `rtmp`, `srt`, `webrtc` | Serve plays (`--listen`) or push to a remote (`--connect`). |
| `export` | `archive <url>` | Record every broadcast under the prefix into an object store. |
| `play` | | Decode and play with sound, in a native window or the terminal, or into Y4M and WAV files. |
| `transcode` | | Publish a just-in-time rendition ladder next to a broadcast. |
| `announced` | `[prefix]` | Follow the broadcasts announced on a relay. |
| `fetch` | `<track>` | Write one group of a track to stdout. |
| `auth` | | Generate, sign, and verify relay JWTs. |
| `repair` | `mp4 <file>` | Finish an `export mp4` recording that was cut short. |
| `devices` | | List capture sources and their ids. |

## Grammar

```text
moq <MoQ side> import <source> [options]
moq <MoQ side> export <sink> [options]
moq <MoQ side> play [options]
moq <MoQ side> announced [prefix] [options]
moq <MoQ side> fetch <track> [options]
```

The **MoQ side** goes first and attaches the process to the network:
`--connect <url>` dials a relay (the path is the auth path), `--connect-token`
presents a token (repeat it to present several, see
[Tokens](/bin/relay/auth#tokens)), and `--broadcast <name>` names the
broadcast. A `?jwt=` in the URL still works, and is how a token reaches a
relay that predates `--connect-token`. A process can
instead host sessions with `--listen`, or both at once, admitting clients the
way the relay does (see [Authentication](/bin/relay/auth)). A listening publisher's
video encoders each follow the most congested session reading their track, as a
`--connect` publisher's follow its uplink, so they back off for it and recover once
it clears or leaves. A slow viewer playing only the audio doesn't lower the video
others watch. Audio keeps its configured bitrate. Listening imports and
exports share the relay's shutdown behavior: SIGINT or SIGTERM sends accepted
sessions a reconnect-to-me GOAWAY and waits up to `--drain-timeout` (default
`10s`), exiting once they have all left. Sessions still open when the window
ends are closed, and the process exits once each has reported its `end` to the
auth server. Sessions on versions without GOAWAY, such as `moq-lite-03`, get
none and are closed the same way. A second
signal exits immediately; `--drain-timeout 0s` closes sessions immediately.
Pending handshakes and admission requests share the same drain window, and an
open stdin pipe does not keep the process alive afterward. Admission is part of
the handshake, so `--listen-timeout` (default `30s`) bounds it too; `none` leaves admission without
a deadline.

`moq import --help` lists the sources and `moq import rtmp --help` a specific
one; every flag is documented there. A `MOQ_*` environment variable `moq` does
not read, such as a misspelling or one meant for `moq-relay`, stops it at startup
with the variable named. Flags renamed between releases are listed in
[MIGRATE.md](https://github.com/moq-dev/moq/blob/main/rs/moq-cli/MIGRATE.md).

```bash
# Publish a file (remux to MPEG-TS without re-encoding)
ffmpeg -re -i video.mp4 -c copy -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --connect https://relay.example.com/anon --broadcast my-stream.hang import ts

# Pull it back out
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export ts | ffplay -

# With a token
moq --connect https://relay.example.com/rooms/1 --connect-token "$TOKEN" --broadcast alice.hang import ts
```

## Import

The `ts`, `fmp4`, `mp4`, and `flv` imports publish the input's own timestamps, mapped
to the wall time the first frame arrived. A timeline that rewinds, such as a
restarted encoder or a looping file wrapping to the top, ends the import with
an error; run it again to publish anew. `import ts` instead republishes when an
MPEG-TS clock steps onto another timeline. The [MPEG-TS guide](/bin/ts) covers
what it carries, `--program`, `--passthrough`, acquisition, and loss. FLV accepts the same
legacy and enhanced-RTMP codecs as the [RTMP gateway](/bin/rtmp).

fMP4 import splits each fragment into one frame per sample, so players need no
MP4 parser. `import fmp4 --cmaf` publishes each fragment whole as
[`cmaf`](/concept/hang#container) instead, keeping the source's exact sample
timing.

`import mp4` splits a regular MP4's audio and video the same way, applying
each track's edit list, and reads a fragmented one too. It extracts CEA-608
captions from H.264 and H.265 video. For separate subtitle tracks in a
fragmented file, use `import fmp4`. A file with its `moov` first
(`-movflags +faststart`) publishes as it streams in. One with its `moov` last,
as most recorders write it, publishes nothing until the `moov` arrives. The
import holds up to 64 MiB of media until then, and refuses a file with more.
Move the `moov` to the front first, without re-encoding:

```bash
ffmpeg -i recording.mp4 -c copy -movflags +faststart faststart.mp4
```

Like the other stdin imports it publishes as fast as stdin delivers, so a file
published at real speed goes through `ffmpeg -re` and `import ts` as above.

With FFmpeg and GPAC installed, publish a 12-second test picture, two AAC
tracks, and English WebVTT captions through `moq import fmp4`. Start the
[local relay](/setup/dev) first.

```bash
just pub audio-languages http://localhost:4443
# While it runs, read the catalog from another terminal.
moq --connect http://localhost:4443 --broadcast audio-languages.hang fetch catalog.json | jq
```

The two tones stand in for English and Spanish audio. The source MP4 tags
them `eng` and `spa`, and the catalog lists them, with the WebVTT captions, as
the BCP-47 tags browsers match: `en`, `es` and `en`.

`import rtsp` pulls an IP camera's H.264 or H.265 video and AAC audio without
re-encoding. RTP rides the RTSP connection, so run it on the camera's network
and the camera needs no inbound port. Credentials go in the URL
(`rtsp://user:pass@camera/stream`), which other local users can read from the
process list. Audio nothing in the stack plays, such as G.711, is skipped with
a warning, and the broadcast goes on video-only. It reconnects with backoff,
including when the camera sends no media for 10 seconds or no keyframe for 30,
until a fatal error (refused access, or no stream it can publish), and
each RTSP session is a new broadcast with its own catalog, since the session's
RTP time restarts; a camera whose clock jumps mid-session is restarted the same
way. Embed [`moq-rtsp`](https://github.com/moq-dev/moq/tree/main/rs/moq-rtsp) for your own supervision,
such as two of a camera's URLs as renditions of one broadcast.

```bash
moq --connect https://relay.example.com/anon --broadcast camera.hang \
    import rtsp --connect rtsp://admin:secret@192.168.1.64/stream1
```

## Export

The `fmp4`, `mp4`, `mkv`, `flv`, `h264`, and `h265` exports pick renditions with
`--video-name`, `--audio-name`, `--video-codec`, `--audio-codec`, `--video <on|off>`,
and `--audio <on|off>` (both default to `on`). `archive` and the gateways refuse
these flags. MPEG-TS has its own repeatable `--track` after `ts`.

```bash
moq ... export --video off fmp4 > audio.mp4
moq ... export --video-name hd --audio off mkv > hd.mkv
moq ... export ts --track video --track audio:lang=eng --track scte35 > feed.ts
```

`export ts` subscribes to every stream by default. Each `--track` adds matches
by kind (`video`, `audio`, `teletext`, `scte35`), source PID (`pid=501` or
`pid=0x1f5`), exact catalog name (`name=main`), or language (`lang=eng` or
`audio:lang=eng`). Match the source's code ignoring case. TS language, teletext
and subtitle descriptors use three letters. Audio renditions can also carry
two-letter codes. `en` and `eng` are distinct.

`video` and `audio` select the corresponding catalog renditions. For whole PES
packets, `video` includes recognized video stream types and `audio` includes LATM
AAC and DVB AC-3/E-AC-3. Use a PID or name for other private streams.
Program SI always stays. The first catalog of each program must match an
elementary stream. Later matches can come and go. A [selective export](/bin/ts#export) skips
padding unless you specify `--mux-rate`. Passthrough carries the whole multiplex
and refuses `--track`.

Every export skips a disabled rendition (catalog `enabled: false`). `h264` and
`h265` move to an enabled sibling when theirs is disabled, and back at its next
keyframe when it re-enables. `fmp4`, `mp4`, `mkv`, and `flv` declare only enabled
renditions in their header. A rendition disabled afterwards keeps its track,
idle until it re-enables.

A rendition whose track fails ends alone while the export still reads another, with
a warning: the muxed exports keep the other media, and the export fails only when
nothing else is left reading. A rendition of the same medium that the catalog
lists afterwards takes its place, as `import capture` publishes a reopened
microphone. `ts` adds it as a new stream; `fmp4`, `mkv`, and `flv` continue the
failed track with it, from its first sync frame past what was written, as long as
it has the same codec configuration.

fMP4 writes one fragment per publisher group; `--fragment-duration` caps it.
The init segment declares every enabled rendition, so it is written only once each can
be described, and the track set is then fixed: a new rendition or a changed
codec configuration ends the export. Restart it to pick up the change. A new
rendition waits instead while a track of its medium could still fail, to take
that track's place.
Annex-B H.264 and H.265 whose catalog codec string and dimensions fix the sample
entry are described at once as `avc3` or `hev1`, with SPS, PPS, and VPS kept in
the samples, so an encoder restarting with a new SPS does not end the export.
Each keyframe carries them, so a keyframe whose sets never appeared ends it.
Other video waits for its first keyframe.

`mp4 --output <file>` records to a new file the way OBS's hybrid MP4 does: it is
fragmented MP4 while recording, so a crash leaves a playable file, and the
broadcast's end or the first Ctrl-C (or SIGTERM) finishes it as a regular MP4 with
its index at the end, without copying the media. Finishing writes everything
received, the fragment still buffering included. A second signal exits at once
and leaves it fragmented, minus that fragment. Unlike `fmp4`, a rendition that
joins mid-recording is kept, though only the finished file indexes it.
`moq repair mp4 <file>` finishes a recording that a crash or second signal left
fragmented, in place and the same way: it indexes every fragment written in full,
late renditions included, and cuts a partial one at the end. Finishing syncs to
disk in an order that keeps the file playable if it is itself cut short, and
`repair` also finishes such a file. It leaves a file alone only when its index is
exactly what its fragments hold.

The recorder holds an exclusive file lock on its output while it records, and the
OS drops the lock with a killed recorder. `repair` refuses a file it can't lock,
since a recorder still has it open and repairing it would corrupt it. A filesystem
without file locks (some network mounts) is refused by both: the recorder won't start there.
On Windows the lock also blocks other programs from reading the file until the
recording finishes, so copy or preview it afterwards.

```bash
moq ... export mp4 --output recording.mp4
moq repair mp4 recording.mp4
```

MPEG-TS export is covered in the [MPEG-TS guide](/bin/ts#export).

## Play

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang play
moq ... play --delay 500ms          # fix the delay instead of measuring it
moq ... play --stretch 500ms        # let audio trail the clock by up to 500 ms before it skips
moq ... play --render terminal --audio off   # video in an SSH session
moq ... play --video off            # audio only, without a window
moq ... play --video off --metrics play.ndjson   # log what the speaker played
moq ... play --output-video out.y4m --output-audio out.wav --metrics play.ndjson   # headless, into files
```

Choose the video output with `--render <window|terminal|kitty|halfblock>`.
The default opens a native window. `terminal` uses Kitty graphics when detected
and truecolor half-blocks otherwise, including inside tmux. Use `kitty` or
`halfblock` to skip detection. Terminal playback requires a TTY on stdout.
Press **q**, **Esc**, or **Ctrl-C** to quit. Redirect stderr with `2>moq.log`
to keep logs while watching.

Playback decodes H.264, H.265, and AV1 video with the platform hardware decoder where
available, and Opus, PCM, AAC-LC, AC-3, and E-AC-3 audio in software. On macOS, AudioToolbox
decodes AAC, AC-3, and E-AC-3 instead, HE-AAC and multichannel AAC included, and adds MP3 and FLAC audio. The opt-in `openh264`
feature adds software H.264, which a host without a hardware decoder needs, and
the opt-in `vpx` feature adds software VP8 and VP9 through the build host's
libvpx. The log names the decoder each track opened. During terminal playback,
logs are available only when stderr is redirected.

Playback trails the live edge by `--delay`. The default, `auto`, measures how
unevenly audio and video arrive with the browser player's
[algorithm](/concept/audio-jitter) and follows the larger target. A duration
fixes the delay. Audio and video play from one clock and stay in sync while both
arrive on time. After a stall, video shows each late frame as it arrives, while
audio slows down and falls behind the clock rather than dropping what arrives
late, then speeds up until it is back on it. Audio that trails by more than
`--stretch` (default 200 ms) skips onto the clock, as video does, and audio
that leads it by as much waits in silence. `--stretch 0` plays
received audio unaltered: late audio is skipped, an underrun is silence, and
drift against the publisher's clock is corrected by a small skip or pad.
Each role follows the catalog, switching rendition when the publisher retires
the one playing. With `--video off`, `--metrics <PATH>` writes a JSON line every
250 ms with the playhead, the delay, every gap and stall the speaker hit, and
the media it trimmed to bound its delay or shed by playing faster, in
the schema the
[audio quality harness](https://github.com/moq-dev/moq/tree/main/test/audio-quality)
reduces to underruns, trims, and silence. A silence the publisher declares, such
as a push-to-talk mute, plays as comfort noise at the level of the quietest audio
heard before it, and counts as no gap or stall. The metrics total that comfort
noise and name the media timestamp each utterance after it resumes from.

The broadcast's announcement is its online signal, followed until the player
exits. Playback starts when the name is announced. A
[restarted publisher](#publisher-runs) starts it over on the new run, with a
fresh catalog, decoders, and clock. When the announcement ends, what is playing
finishes and the player waits for the name to return. The log names each run's
identity. A refused broadcast request, as from a relay's on-demand route before
its publisher starts, waits for the route serving the name to change. A catalog
with nothing this build can play ends the player.

Playback is behind the `play` feature, since it pulls in windowing and
audio-device dependencies:

```bash
cargo install moq-cli --no-default-features --features play,openh264
```

`--output-video <Y4M>` and `--output-audio <WAV>` play into files instead of a
window and speaker, and need neither the `play` feature nor any device: every
default build has them. The player paces them as it would present them, so the
Y4M file gets each picture when it would show, and the WAV file (48 kHz, 16-bit
stereo) every sample frame from the player's start, silence included. A medium
without a file is not played. A Y4M file holds one size, so pick one rendition
with `--video-name` if the broadcast has several; a size change ends playback
with an error. Playback ends once the broadcast's media ends. With file output,
`--metrics` takes video too, and writes one `frame` line per picture written
(`index`, `pts` in microseconds, and the presentation `wall` time in
microseconds since the Unix epoch), then a final `manifest` line: the `moq`
version and MoQ `implementation`, the `transport` and `version` negotiated, the
catalog's `clock` (the wall time of PTS zero), and for each medium its
`rendition`, `codec`, `decoder` backend, and counts, with audio's `start` wall
time, `sample_rate`, and `channels`. A benchmark reads it to check nothing fell
back silently and to measure glass-to-glass latency and lip sync.

`moq play` skips disabled renditions. If none are enabled, it waits for a later catalog. Disabling the current rendition stops it and selects an enabled replacement.

## Capture

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang import capture
moq ... import capture --display --system-audio          # share a screen with its sound (macOS, Windows, Linux PipeWire)
moq ... import capture --window 39193 --app-audio 'C:\Program Files\Mozilla Firefox\firefox.exe'   # one window with one app's sound (Windows)
moq ... import capture --video off --app-audio com.valvesoftware.Steam   # one Flatpak app's sound (Linux PipeWire)
moq ... import capture --window 39193 --audio off        # one window (macOS, Windows, X11)
moq ... import capture --window --audio off              # system window picker (Linux Portal)
moq ... import capture --camera 0 --width 1280 --height 720 --fps 30 --bitrate 3000000 --codec h265
moq ... import capture --video demand                    # also gate video on demand
moq ... import capture --rendition sd=0.25              # add a quarter-size simulcast rendition
moq ... import capture --audio on                        # encode audio continuously
moq ... import capture --video-file in.y4m --audio-file in.wav   # pace files instead of devices
moq ... import capture --video-file in.y4m --audio off --loop    # publish a clip forever
```

Video goes through the platform hardware encoder, with an H.264 software
fallback when built with `openh264`, and audio is Opus; [moq-video](/lib/rs/moq-video) lists the
backends. An audio device that fails mid-session, such as a USB microphone
re-enumerating, is reopened every 0.5 to 4 seconds as a new audio track. One
still failing after 10 seconds ends only the audio track: video keeps
publishing, and the import exits with the audio error once it stops. A muxed
export of the broadcast follows each reopened track. A device
that fails to open at startup ends the import at once. Audio appears
in the catalog once its device opens; a microphone permission prompt leaves
other media available. The camera and
microphone stay open while publishing, so a late
subscriber can fetch the recent past. Choose each medium with
`--video <on|demand|off>` (default `on`) and `--audio <on|demand|off>`
(default `demand`). `on` encodes for the whole publish, and `off` publishes no
track of that medium. Audio's `demand` keeps raw PCM, up to `--max-age` or 30
seconds, while nobody listens, and encodes that retained history when a
subscriber arrives. Video's `demand` captures and encodes only while the track
has a subscriber, leaving nothing to fetch from before the first viewer; video
still opens its source once at startup to probe the mode it negotiates.
`--bitrate` is a ceiling that
backends with live bitrate control lower to fit the connection.
`--rendition NAME=SCALE`, repeatable, also publishes `video/NAME` from the same
capture, each frame scaled to SCALE of its pixels (0.25 is half the width and
height) at a bitrate derived from that size, like the web publisher's simulcast.
Each one encodes only while watched, and with `--video demand` the source stays
open while any rendition is. The renditions share the connection smallest
first: under congestion the smallest keeps playing while larger ones pause.
`moq devices` prints every source id. On Windows, `display:N` is an
enumeration index rather than a stable monitor id, so re-run `moq devices` if a
saved selector picks the wrong screen.

On Wayland, bare `--window` and bare `--display` ask the system portal to
choose one window or screen; there is no id to look up or supply. An explicit
`--window <id>` or `--display <id>` still selects a native source, including
XWayland's through their `x11:` ids, and any other id fails rather than opening
the picker. Once the user picks, the portal's restore token is kept in
`$XDG_STATE_HOME/moq/portal/screen.token` or `window.token` (under
`~/.local/state` when unset, readable only by the user), so a later run
reopens the same source without the picker on a compositor that keeps grants.
Delete the file to pick again; stopping the share from the desktop clears it.
Bare `--window` requires a Linux build with `pipewire`; other builds require an
explicit window id.

On Linux, `--system-audio` records the default output's monitor, so it follows
a switch to another output and, unlike macOS and Windows, includes what `moq`
itself plays. `--app-audio` takes the id `moq devices` lists for an application
with a playback stream open: a Flatpak's app id, otherwise its executable's
path. Every stream the application and the processes it started play is mixed
in, including streams opened after capture starts. Unlike Windows, which
refuses an application with a second copy running, Linux mixes every running
copy (each sandbox of a Flatpak, or each process running the executable) and
ends the capture when the last one exits. Wine and Proton run every Windows
program through one preloader executable, so all of them share one id. Both
need the `pipewire` feature and a session manager such as WirePlumber.

`--video-file <Y4M>` and `--audio-file <WAV>` replace the camera and microphone
with files, read in real time as the devices would deliver them, and need
neither the `capture` feature nor any device: every default build has them,
encoding H.264 in software when no hardware encoder opens. Both start at one
instant, so the files' own alignment reaches the wire. Y4M must be progressive
8-bit 4:2:0 at an even size, and WAV 48 kHz 16-bit PCM or 32-bit float, mono or
stereo; anything else is refused at startup. A file can't be mixed with a device
source, so give both files, or turn the other medium off with `--video off` or
`--audio off`. `--bitrate`,
`--audio-bitrate`, `--codec`, `--software`, `--hardware`, and `--rendition`
apply as they do to devices, and the encoders follow the connection's estimate
the same way. At the end of the files the import finishes its tracks and exits
after `--linger` (default 30 s); `--loop` starts them over instead, so it never
ends and takes no `--linger`. `--video demand` or `--audio demand` waits
for the first subscriber before reading either file.

Device capture requires the `capture` feature, plus `openh264` on a host without a hardware
encoder. On Linux the microphone needs the ALSA
headers, and Portal screen/window capture and `pipewire:` cameras also need the `pipewire`
feature (links libpipewire).

## Transcode

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang transcode
moq ... transcode --rung 720:2500000 --rung 360:600000 --encoder nvenc --decoder nvdec
moq ... transcode --rung size=1080,bitrate=8000000,codec=h264,fps=30 --codec-fallback
moq ... transcode --no-video-rungs --audio-rung codec=opus,bitrate=32000,layout=mono
```

Use `--audio-rung codec=opus` to make Opus stereo or mono available on Linux and
on audio-only broadcasts. Repeat the flag for more targets. Choose `mono` (1) or
`stereo` (2), as in `layout=mono` or `bitrate=96000,layout=stereo`.
Each language and label keeps its originals. A source with the requested codec
and layout suffices if it meets the bitrate cap. Use `--no-video-rungs` to
reference the original video without opening video codecs on this host. AAC output requires macOS or Windows. Linux supports Opus and PCM. Linux AAC support awaits the clean-room `kodecs-aac` encoder.

Video rung sizes are the coded frame's short side. A 1080x1920 portrait source
produces 720x1280 and 360x640 rungs. Catalog rotation is preserved.

A rung keeps the released `size:bitrate` form, such as `720:2500000`, or uses
comma-separated `key=value` pairs such as `size=1080,bitrate=8000000,codec=h264,fps=30`.
The codec (`h264`, the default, or `h265`) and frame rate cap are optional. Add
`--codec-fallback` to keep rungs whose codec differs from the source at any bitrate
and rank them below the source for players that cannot decode it. Rungs still cannot
exceed the source's size.
Without that flag, codec selection does not alter filtering. A faster source is divided down to the cap, keeping every other frame
for 60 to 30 or 50 to 25 fps, with each group opening on its keyframe in place
of the frame due next; a source that advertises no frame rate leaves a capped
rung out, as does one whose declared longest group (`sync.interval`) spans fewer
frames than the cap divides by. Video groups shorter than that interval, such as
ones cut to an interval the audio sets, still run above the cap while they last.
Publishes `cam.hang/transcode.hang` whose catalog references the source's
rendition and adds rungs only encoded while someone watches them. Interlaced
sources can get a progressive rung at the same size. The source is the
largest rendition this host can decode, so a software-only host transcodes
from H.264 rather than a larger H.265 or AV1 one. When the source changes
resolution, rungs are resolved again: one that no longer fits finishes, and
one whose size changed comes back under a new name (`video/360p.2`). Requires
the `transcode` feature, plus `openh264` for software H.264.
A restarted source retires the old ladder and publishes a fresh derivative
identity at the same output path. A clean end waits for the source to return;
stop the command to finish following. A source catalog that fails, as a relay's
on-demand route refuses it before the publisher starts, waits for the next
identity serving the source. An encoding failure ends the command.

Hardware encoders cap open sessions per device, and a device shared with other work
refuses one sooner. `--encoder-sessions N` lets at most N video encoders serve at once, across
live rungs and fetched groups, plus one that opens briefly to probe a new rung; past N, an
encoder waits for one to close. Without it, every rung and fetch opens its own.

## Announced

```bash
moq --connect https://relay.example.com/anon announced
moq ... announced room --json
```

Follows the broadcasts announced on a relay over MoQ, with the session's own
auth: the live counterpart of the relay's HTTP `/announced/<prefix>`. Paths are
relative to the `--connect` path. On a terminal it redraws the live list;
piped, it prints `+ path` and `- path` as broadcasts come and go. A name
starting with `.` stays hidden unless `prefix` names it.

## Fetch

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang fetch catalog.json | jq
moq ... fetch video/hd --group 42000 --json
```

Writes one group of a track to stdout over MoQ, the counterpart of the relay's
HTTP `/fetch`: the newest, or the one that starts at `--group` in the track's
timescale. It exits non-zero when the broadcast or group is not found. A group
past the live edge of a track fed over `moq-lite-07` is waited for until it
is produced, for up to 30 seconds. [Inspect a relay](/bin/inspect) walks through
`announced` and `fetch` next to their `curl` equivalents.

## Archive

Recording through our publishers and relays needs `moq-lite-07`, the default,
on every hop for track discovery. Older moq-lite versions cannot list tracks,
and our moq-transport publishers refuse the listing. See
[Archives](/concept/archives#discover-and-record) for storage and serving limits.

```bash
# Record every broadcast announced under `event`
moq --connect https://relay.example.com/anon --broadcast event export archive s3://recordings

# Replay one recorded broadcast under another name
moq --connect https://relay.example.com/anon --broadcast event-replay.hang import archive s3://recordings/event/@<token>
```

`export archive` records every broadcast announced at or under `--broadcast`
with [moq-archive](https://docs.rs/moq-archive), each stream under
`<broadcast>/@<token>` in the store, until the connection ends. The `<token>` is the
same 16-hex-digit hash of the stream's identity that its [HLS](/bin/hls) URLs carry, and the
export logs it beside the identity as each recording starts. Like
`announced`, it leaves out a broadcast whose name starts with `.` unless
`--broadcast` names it. A broadcast path segment that starts with `@` is
stored as `%40`, so no recording lands inside another. Every track is stored as its own objects, cut about every 2 s
of media (or wall clock for an [untimed](/concept/moq-lite#subscriptions)
track) and at least every 4 s, splitting a long group between frames. A broadcast restarted under a new
[identity](/concept/moq-lite#publisher-identities) records under its own key; a route
over an older wire gets a fresh identity each time it announces, so it never
resumes or stitches into an older recording. A broadcast whose recording fails is logged and
dropped, and every other keeps recording; only the origin failing ends the export.
`--retention 1h` keeps only the last hour, a DVR, deleting older objects
`--retention-grace` (default 30 s) after they leave the window.

`import archive` republishes one recorded broadcast, the `<broadcast>/@<token>`
prefix `export archive` wrote, as an ordinary broadcast under a new identity: every
track, the catalog included, with its original groups, frames, timescale, and
priority. Each track is live from its newest stored group and serves older
groups from the store on request, with no max age, so the whole recording stays
reachable. A recording still being made is followed, checked every `--refresh`
(default 1 s), until `export archive` marks it complete; one whose export
stopped early stays live, so a fetch past its newest stored group waits for one
that never comes until the reader gives up. It refuses a prefix with no recording, or with keys
`export archive` does not write.

Broadcast path segments are percent-encoded as one key segment each. When passing a stored
key in an import URL, URL-encode its literal `%` characters too: broadcast `a\/b` records
under `a%2Fb/@<token>`, which the import URL names as `s3://recordings/a%252Fb/@<token>`.

Store URLs are `file:///absolute/path`, `s3://bucket/prefix`,
`gs://bucket/prefix`, or `az://container/prefix`, with credentials from the
usual `AWS_*`, `GOOGLE_*`, and `AZURE_*` environment variables. A store URL
with a password, query, or fragment is refused, since no store reads them, and
logs and errors print it without its userinfo.

## Multiple stages

Separate stages with `--` to bridge several broadcasts, or both directions,
over one connection:

```bash
moq --connect https://relay.example.com/anon \
    import --broadcast event.hang srt --listen 0.0.0.0:9000 \
    -- export --broadcast event.hang hls --hls-listen 0.0.0.0:8080 \
    -- export --broadcast event.hang archive file:///recordings
```

These exporters read the local import through their shared origin, so recording
here needs no network track discovery.

## Publisher runs

Each run of `moq` announces under a fresh random
[identity](/concept/moq-lite#publisher-identities), kept across reconnects.
The RTMP, SRT, and WHIP ingests mint one per connection instead, `import
rtsp` one per RTSP session, and `import ts --program all` one per program.
No importer continues its timeline across a restart, so `moq` has no
flag to set a stable identity and refuses one. A publisher that does continue
its timeline sets one on its route in a library, such as `RouteOptions::with_identity` in Rust
or `origin.route(path, { identity: { id, epoch } })` in JavaScript; see
[identity and recovery](/concept/identity).

A restarted process takes the name at once: viewers see the broadcast restart,
and their next subscribe reaches the new run instead of waiting for its group
numbers to catch up. A relay ranks the route that entered it for exactly the
path newest first at an equal cost, so the restart wins over the old run's
lingering session. Identities cross a connection only on moq-lite 07, which is
opt-in; over other versions the receiving session mints one per announcement.

Each independent importer publishes its own identity, even when two importers
read one stream and publish one path. See [Redundant ingest](/setup/redundancy) for
same-path switching, subscriber-controlled selection on separate paths, and
several routes to one publisher.

An importer announces once its catalog names a servable track. Input that ends
before then, such as an empty input or a header that configures no track,
exits 1 without announcing.

## Cluster

The CLI reads the same `--cluster-*` flags as `moq-relay` and publishes on the
cluster origin, so a `moq` process can join a relay mesh directly. See
[Clustering](/bin/relay/cluster).

```bash
moq --cluster-lan import capture
moq --cluster-lan --cluster-lan-secret /etc/moq/cluster.key import capture
```

`--cluster-lan` advertises this process over mDNS and meshes with every other
MoQ process and `moq-relay` on the LAN, with no other configuration. Without
`--cluster-lan-secret`, anyone who can reach the listener joins, so leave it
unset only on networks you trust. `--cluster-connect` is a MoQ side on its own,
so it needs no `--connect`. `--connect-token` goes only to `--connect`, never to
a cluster peer: give those `--cluster-token`. Cluster QUIC dials leave from the
listening socket (`--listen`, or the `--cluster-lan` listener), so a peer sees
them come from the address it reaches this process at, and `--connect-bind` is
refused beside them. With no listener, WAN cluster dials (`--cluster-connect`,
`--cluster-api-url`) share a client on `--connect-bind`'s address. `--connect`
binds it too, so a fixed `--connect-bind` port with both `--connect` and a WAN
cluster peer is refused at startup: use port 0, or drop `--connect` (unset
`MOQ_CONNECT` if it supplies the URL).

A process dialing several peers keeps running while one is down, so its log is
how a supervisor sees lost redundancy: each peer logs `state="down"` at warn when
its last session ends and `state="up"` at info when one serves again, with the
peer's URL (no credentials) and `reconnects`, how often it has come back.
A drop and return too quick to see singly still logs one of each, except while
a credential renewal overlaps two sessions. A renewal's replacement seen only
after the old session ended logs `down` and `up` but counts no return.

## Auth

```bash
moq auth generate --algorithm ES384 --out private.jwk --public public.jwk
moq auth public --key private.jwk --out public.jwk
moq auth sign --key private.jwk --root rooms/123 --publish alice --subscribe '' > alice.jwt
moq auth verify --key public.jwk --in alice.jwt
moq auth serve --listen 127.0.0.1:4440 --key-dir keys/ --public-subscribe anon
```

`--publish` and `--subscribe` take prefixes: `alice` covers `alice` and
everything beneath it, and `''` is everything under `--root`. A wildcard such as
`alice/**` is refused. `moq auth serve`
answers a relay's auth requests with the same keys (see [Auth
server](/bin/relay/auth#auth-server)). It also reads every setting from an
optional TOML file (`moq auth serve auth.toml`), where flags win and
`[mtls.certificates.<sha256>]` scopes a client certificate by its
[chain](/bin/relay/auth#mtls); it reloads the file when it changes.
`moq auth sessions` and
`moq auth revalidate` list and re-check sessions on a relay's internal
listener; a re-check asks the auth server again, and its reply is what kicks.
Each [filter field](/bin/relay/http#get-sessions) has a flag, such as `--prefix` or
`--identity`. Flags add to a filter already in `--internal-url`, and the relay
refuses a field given twice.
See [Authentication](/bin/relay/auth).

## Retention and latency

`import --max-age` (default 30 s) tells relays how long a superseded media group stays
fresh and fetchable, which the [HLS gateway](/bin/hls) depends on. `import archive`
refuses it: a replay advertises no max age, and the archive's retention bounds what it serves. `export fmp4`, `export mp4`,
`export h264`, and `export h265` take `--max-delay` (default 500 ms): how far a stalled group
may fall behind the live edge before *this* consumer skips it. Raising
`--max-age` never delays playback.
At stdin EOF, `import` keeps the finished broadcast announced for
`--linger` (default 30 s) from the end, so a subscriber that arrives late, such
as a player that read the final catalog after the end, still gets the tail;
`--linger 0s` closes it at once, and Ctrl-C ends the wait early. A gateway
import does the same at a clean end: an RTMP unpublish (`deleteStream`) or
completed play, the end of an SRT stream, a WHIP `DELETE`, a clean WebRTC
peer close, an HLS playlist ending with `EXT-X-ENDLIST`, or the end of
`import capture`'s files. A dropped connection or an error closes the
broadcast at once. A reconnect publishes a new
[identity](/concept/moq-lite#publisher-identities) at the same path, which takes over
the path while the old broadcast finishes its linger. `import rtsp` redials
after every session, so it closes each run at once and refuses `--linger`, as
do `import archive` and `import capture` from a device or with `--loop`.

The first Ctrl-C or SIGTERM skips the linger. Stdin, capture, HLS, RTSP,
RTMP, SRT, and WebRTC imports finish their media and catalog tracks before
the process exits, so readers see a clean end. A second signal exits at once
and leaves them unfinished. Stopping `import archive` removes the route
without ending the recording.

`export ts`, `export flv`, `export rtmp`, and `export mkv` take `--delay` instead, like an SRT
receiver's latency, all tracks in decode order, so two exporters of one broadcast
emit the same order. FLV and MKV mux each frame that long after its decode time
(default 500 ms). TS output runs that far behind the source (default 1 s): the
send-ahead that fills a receiver's buffers comes out of the same budget, and 1 s
fits a broadcast-sized CPB. A source that sends no track ahead of its decode
time, as RTMP and browser publishers do, trails by the video's send-ahead on
top. A frame arriving after its deadline is dropped, and video resumes at its
next keyframe. The delay also bounds how stale a group may get, so `--delay 0`
writes each frame as soon as it is read and drops none as late, but still skips
a stalled group once a newer one is ready. `export ts --passthrough --rtp` needs a
nonzero delay to pace its datagrams by.
FLV, MKV and RTMP refuse the released `--max-age` spelling with a migration
message. The output follows the source's clock within what ISO/IEC 13818-1
allows a TS PCR. A source further off fails the export, naming its rate, once
it has used half the delay; a brief network stall only drops what it made late.
A feed more than 0.1% off real time is no clock: an importer starved of CPU, or a
path narrower than the media draining its backlog oldest first. It costs latency
instead. Once it leaves the frames the delay behind, the export drops what it made
late and re-anchors the clock a delay behind them, as after a pause. It does so
once per timeline, which a pause doesn't renew: falling that far behind again once
a new group arrived fails the export, even after the rate settled between, as a
path's backlog drains back ahead once it widens while a starved importer never
catches up. Within a group, which the relay cannot expire before the next one
starts, the lag only drops late frames, until a track's frames have missed every
deadline for ten minutes: video whose group never ends, refreshed without
keyframes, fails then.
One running the delay ahead of where it ever lagged fails too,
unless the relay skipped media in the last ten minutes, each skip renewing that:
a backlog it trimmed drains ahead.
A timeline that steps further than the delay absorbs with no restart marker, as
a changeover between two encoders whose clocks disagree, re-acquires the clock
as at startup rather than read the step as drift. A source that pauses for longer
than the delay and resumes where it stopped loses nothing: the export holds its
late frames for up to the delay, then re-anchors the clock a delay behind the
frames after the pause. A stall whose backlog catches up keeps the clock and
drops what it made late. A source that falls that far behind again before the
re-anchored clock has settled, a track that does while the others keep sending,
or one that keeps falling further behind, ends the export with an error, so a
supervisor can restart it.

`export ts --passthrough` writes the source's packets back out unchanged, or
with `--rtp udp://HOST:PORT --rtp-rate BPS` sends them as RTP for an ST 2022-7
pair; see [passthrough](/bin/ts#passthrough-mode).

A stdout export ends when its catalog ends and its media has drained, so
finishing only the media tracks leaves it waiting for catalog updates.
`export ts --passthrough` instead ends with its track, once the packets it
buffered are out, even while the catalog stays open; only a catalog that ends
without naming the track ends it first. A publisher that leaves still gets what
the export buffered of it out on schedule first. `export ts --follow 10s` then
waits that long for the same publisher identity to come back, and carries on
with the same stream. A return that refuses its catalog keeps it waiting for the
next announcement; if the follow runs out first, it exits 1 with that
refusal. One that goes before serving, such as one still routed through a dead
session, is no return. A replacement (a restarted publisher, under a new
[identity](/concept/moq-lite#publisher-identities)) exits 1 unless `--stitch` follows
it as a full program switch: a new PMT from its catalog, with every PID flagging
the break. A stitch waits for the replacement's first catalog snapshot until it
arrives or the replacement goes, keeping the old publisher playing meanwhile,
so even the default `--follow 0s` switches to a replacement that is still
starting. After the catalog arrives, the old identity keeps feeding for up to
`--follow` while the replacement acquires its clock and first usable media.
Its subscriptions take lower priority so the replacement can acquire on a
congested link. The marked switch drops the old identity's buffered tail, so
the replacement plays at `--delay` rather than behind it. An unimpaired switch
usable within that window adds no gap. Congestion can starve the old identity
sooner or leave the replacement acquiring past the window, causing a gap. With
`--passthrough`, the old identity keeps playing for up to `--follow` until the
replacement's live subscription delivers the first object of a group; then the
old identity's buffered tail goes out on its clock, followed by the replacement's
packets verbatim from that group start, so the seam is each PID's continuity break.
Timestamps across identities are not aligned. Without `--stitch` the export
stays on the old publisher while it is up. Only lite-07 sessions carry
identities, so on the default version every return is a replacement. A failure other than the
publisher leaving, such as a codec TS cannot carry, exits 1 at once. Only `ts`
can mark a break, so the other formats refuse `--linger`, the released spelling
of `--follow`.

## Reports and feedback

`import --report` names a track in the catalog's `stats` section and reports
what each rendition has written, about once a second while someone subscribes,
with the connection's RTT, estimated send rate, and loss. The stdin imports, capture, and
HLS, RTMP, SRT, RTSP, and RTC gateways publish reports. Capture includes
the encoder target bitrate and skipped audio or video frames.

`import --echo-path <path>` asks for feedback under a relative path.
From `room/event`, `viewers` resolves to `room/viewers`. Grant viewers publish
access there. Capture also needs subscribe access there to adapt its encoders
to a sole reporting player's receive rate. A second reporter, stale rate or
departure releases the cap. Other imports only solicit feedback.
`export --echo <name>` answers: under the catalog's `echo` path it publishes
`<name>.echo`, reporting what each rendition the export reads has received and
its newest arrival, until the export ends. It covers the stdout container
exports and `export ts --passthrough --rtp`. `play --echo <name>` also reports
the receive rate, decoder and playout counters.
Both read feedback solicitations from a hang catalog.

Archive imports replay the recorded tracks verbatim, including any publisher
reports and catalog echo path. They refuse both `--report` and `--echo-path`.

The `report`, `health`, and `echo` sinks print JSON lines. `export report`
follows one broadcast's report track until the broadcast ends; `export health`
prints the same follow as [health](/concept/stats#health) instead, each report graded
against the one before it over the time their `uptime`s span (a report without one has
nothing to diff against); `export echo`
prints `{"broadcast", "feedback"}` for every `.echo` broadcast under
`--broadcast` as they come and go, reading one that ends for 5 s more for its
final report. Each sink stops reading a report that grows past 1 MiB.

```bash
moq ... --broadcast event import --report --echo-path viewers ts < feed.ts
moq ... --broadcast event export report
moq ... --broadcast event export health
moq ... --broadcast event export --echo alice ts > out.ts
moq ... --broadcast viewers export echo
```

Counters are cumulative for the life of the process: a rendition that ends
keeps its final counts, and one that returns under the same ID continues them.
A report holds 1,024 rendition IDs at most: past that, each new ID replaces
one that has ended.
[Stats](/concept/stats#media-reports) has the schema.

A TS import adds an `mpegts` section: each elementary stream's access units
and quiet time, and the TR 101 290 counters it logs. A TS export adds its
streams' rows and a `release` section: frames dropped late, the margin frames
arrive with, and its clock's offset and drift from the source. A passthrough
reports `release` alone at export and neither at import. See
[MPEG-TS sections](/concept/stats#mpeg-ts-sections).

## Debugging

`RUST_LOG=debug` prints the negotiated version and every subscription.
`moq --connect <url> announced`, or `curl http://relay:4443/announced`, confirms the
relay is reachable and shows what it holds; see [Inspect a relay](/bin/inspect). Connection refused means UDP isn't getting through; certificate
errors on a dev relay want `--connect-tls-insecure` or the `http://`
fingerprint flow.
