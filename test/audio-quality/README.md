# Audio quality

Plays a tone in headless Chromium and in the native `moq play` over a seeded, impaired UDP path and
grades what the listener would have heard: how often the ring ran dry, how much audio the player
threw away, how much of the run was silent, how far audio trailed the clock video plays from, and
where the playout delay settled. A regression in
any of them fails a row against [`budgets.json`](budgets.json) instead of arriving as a bug report,
and a divergence between the two players shows up as one failing where the other passes.

```bash
just test audio-quality                                        # the whole matrix, 60s a row
just test audio-quality --list                                 # what it would run
just test audio-quality --profiles mild --codecs opus --duration 20
just test audio-quality --runtimes chromium                    # the browser player and the replays
just test audio-quality --runtimes native                      # the native player only
just test audio-quality --out ~/runs/after                     # keep the run directory
just test audio-quality --enforce                              # fail on the budgets
just test audio-quality --profiles bursty --capture --out ~/runs/burst # keep arrival evidence
just test audio-quality --replays                              # the replays only, in seconds
just test audio-quality --av --duration 85                     # audio beside a video ladder, bloated
just test audio-quality --listen --out ~/runs/listen           # real speech and music, recorded for ears
```

The matrix is runtime x codec x profile: 14 browser rows and 14 [native rows](#native-rows), about 35
minutes, plus 6 [replay rows](#traces) of recorded arrivals. `--profiles`, `--runtimes`, and `--codecs` take comma-separated
lists; `--seed` replays a given impairment. The table prints either way, and only `--enforce` (which
the weekly job passes) turns a breach into a failed run.

## Rows

| Axis | Values |
| --- | --- |
| runtime | `chromium` for `@moq/watch`, `native` for `moq play`; the recorded traces replay through the browser player |
| codec | `opus` at 48 kHz over fMP4, `aac` at 44.1 kHz over MPEG-TS |
| profile | see below |

| Profile | Path | Delay |
| --- | --- | --- |
| `near-zero` | through the shaper, untreated | auto |
| `mild` | 5 ms one way, 5 ms Gaussian sigma, in order | auto |
| `wide` | 40 ms one way, 40 ms Gaussian sigma, in order | auto |
| `bursty` | batches of seven datagrams, released within 160 ms | auto |
| `step` | 5 ms one way, stepping to 60 ms at 30 s | auto |
| `congestion` | 1 Mbit/s down behind a 1 s queue, collapsing to 16 kbit/s from 25 s to 26.5 s | auto |
| `fixed-250` | through the shaper, untreated | a fixed 250 ms |

`fixed-250` is the control: every other row adapts, so without it the whole matrix could pass while a
fixed preset regressed, and a fixed preset is what many viewers land on. Loss, reorder, and rate
limits stay off but for `congestion`: the buffer's job is absorbing arrival spread, and congestion
response would make a failure hard to attribute. The `mild` and `wide` profiles preserve datagram order and share one path across the page's sessions.
`bursty` and `step` use the shaper's named profiles on that same shared path. The step is timed from
shaper startup, before the page connects; the driver gives up on a row with no audio 20 s in, so the
measured window starts before the step, and `--duration` must exceed 30 s so playback spans it.

`congestion` ([`congestion.toml`](../../rs/moq-shaper/profiles/congestion.toml), built into moq-shaper) is a queue that fills until it drops, as a
congested link's does, rather than random loss. The tone needs about 140 kbit/s, so for a second and
a half the queue holds its full second of wait and drops the rest, longer than any row's target.
When the rate returns, the transport delivers the backlog, the queue's and every retransmit. The
row grades the audio the player trimmed and how long audio took to return to the clock
(`recover_ms`). Like the step, the change is timed from shaper startup, and `--duration` must
exceed 30 s.

Keep the outage in `recover_ms`: the listener hears the whole gap. To separate delivery from
catch-up, run Chromium with `--capture`. At each sample subtract the largest `timestamp + duration`
received by its `at` from its `clock`. Even a player skipping straight to the newest audio cannot
get closer from behind. Compare that gap with the pre-stall median lag plus one frame.

In [run 49172158894](https://github.com/moq-dev/moq/actions/runs/49172158894), 2 s after the first
stalled sample the newest audio still trailed by 493 ms (Opus) and 447 ms (AAC). The first unstalled
sample came 2255 and 2251 ms after onset respectively. Opus took another 751 ms to return within
a frame, AAC was already there. Both native rows returned in 2749–2750 ms with no increase in
the acceleration counter across the outage. Aim for recovery within about 2 s once current
audio is available again. The 200 ms default stretch limits how much lag the player tries to
make up at 10% before skipping.

The AAC arm keeps ffmpeg's default PES packing, whose multi-frame bursts are the flush-span shape
the reporter measured on the public relay (#3477). The source is a sine tone rather than a film, so a
quiet quantum at the output is always a gap or a stall and never the soundtrack.

## The path

```text
  page or moq play  ──UDP──▶  moq-shaper  ──▶  moq-relay     WebTransport, the impaired path
  moq (opus, aac)  ─────────────────────────▶  moq-relay     the publishers, on the clean path
```

Every port is reserved for the run ([the harness contract](../README.md)), and the shaper is the
same `moq-shaper` binary the [transport drills](../drill/README.md) run under, so the two share one
impairment implementation. It exits nonzero when a configured impairment never acted, and that
voids the row.

The shaper carries UDP and nothing else. The page fetches `/certificate.sha256` from the address it
dials, so the driver answers that fetch with the relay's own hash (the certificate is pinned by
hash, so a different port needs nothing more). With nothing listening on TCP there, the WebSocket
fallback cannot connect: the session is WebTransport through the shaper, or the row is void.

## Native rows

Outside the [A/V rows](#native-av-rows), the `native` runtime is the shipped binary,
`moq play --video off`, through the same shaper on the same
profiles, writing [`--metrics`](../../doc/bin/cli.md#play) samples in the `Sample` shape below, which
the same analyzer reduces and the same budget file grades. It plays through the production
ALSA/cpal output into a private PulseAudio null sink ([`../lib/pulse.py`](../lib/pulse.py)), one per
row, as [`native-play`](../native-play/README.md) does, so a real device callback is part of what is
measured. The driver dials the shaper with the relay's certificate pinned by hash and voids the row
unless the player's log names WebTransport.

The counters come from the player's output callback rather than a tap on its output: it folds every
buffer it plays into 128-frame quanta at the device rate and classifies each by what the ring
supplied (`moq_audio::playback::Observer`). The meanings are the browser's, with three differences
in what the native player does:

- Its ring stretches received PCM onto the shared clock by the page's rule. A ring that still runs
  dry emits silence until a cushion of received PCM arrives; `silence` counts that padding.
  Native `stalled` is only a sink with nothing written yet.
- The playhead is projected from the player's last write at the wall rate and held at its end; the
  write sounds after what the sink holds and the device's own delay.
- `device` is the host's reported output latency, with no `baseLatency`, and `render_load` is
  unmeasured.

These rows grade end-to-end budgets with real device noise in them. They do not compare the two
players' target series, so a difference in totals alone says nothing about the estimator.

## A/V rows

`--av` plays audio beside video through an impaired downlink instead of the tone alone: whether audio
outlives video's congestion, how the picture freezes, recovers, and climbs down and back up its
ladder, and how smooth video cadence stays under Wi-Fi jitter while NetEQ moves the shared target.
Four profiles, each in both codecs. The native player plays the first two, [into files](#native-av-rows):

| Profile | Downlink, timed from shaper startup | Delay |
| --- | --- | --- |
| `av-steady` | 4 Mbit/s behind a 1 s queue throughout: the control | auto |
| `av-bloat` | 4 Mbit/s behind a 1 s queue, 450 kbit/s from 30 s to 45 s | auto |
| `av-staircase` | 4 Mbit/s behind a 1 s queue, then 1 Mbit/s at 30 s, 450 kbit/s at 42 s, 1 Mbit/s at 54 s, 4 Mbit/s at 66 s | auto |
| `av-wifi` | unthrottled 8 ms + 12 ms gaussian jitter with 8-datagram / 40 ms clumping, spiking to 40 ms jitter from 30 s to 45 s | auto |

The profiles are files under [`profiles/`](profiles), with 10 ms each way. Each low stair has room
for audio and the next rung down but not the rung above, behind a queue that fills to a second of
wait and drops the rest, as a bloated link does, rather than random loss. `--duration` must exceed a
profile's last change, and 85 s (the default with an A/V profile) leaves the staircase about twenty
seconds to climb back. Each first change comes at 30 s, past the driver's 20 s startup allowance
plus the warmup, so a slow start never voids the row.

The publisher sends media QA's pattern, as its native publisher does (`run_native_media` in
[`../interop/interop.sh`](../interop/interop.sh)): ffmpeg's frame counter and sweeping bar as three
constant-rate H.264 rungs (640x480 at 1.2 Mbit/s, 480x360 at 500 kbit/s, 320x240 at 200 kbit/s, one
keyframe a second), beside its stepped tone at 128 kbit/s, in one fMP4 into `moq import`. Constant
rate is what makes each rung's bitrate what it costs on the wire. [`ladder.json`](ladder.json) holds
the sizes and rates for both the encoder and the analysis, which fills in any bitrate the catalog
does not declare. The page shows the
player at the top rung's size, since the player never picks a rendition larger than it is shown.

The audio metrics are the tone rows'. The probe also records every picture the canvas paints, with
the audio playhead at that instant, and the analysis places the profile's rate changes on the page's
clock from the shaper's start, which `run.sh` stamps in `shaper-<tag>.start`. A picture's rung is
the advertised height nearest its own. From those (`src/video.ts`):

- `video_freezes`: gaps between pictures longer than two frame intervals, and a last picture held
  that long at the window's end. `video_freeze_ms` sums them, with the longest as `max`.
- `video_cadence_ms`: inter-frame paint cadence deviation (`|dt - frame interval|`) at `p95` and
  `max`, catching micro-stutters shorter than a freeze as well as burst dumps.
- `video_bursts`: consecutive pictures painted less than half a frame interval apart, such as parked
  frames dumped after an unpaced delay drop.
- `video_late`: the player's own count of video frames received past their playout deadline across
  the window.
- `video_skew_ms`: each picture's gap to audio as it went up, the audio playhead minus its timestamp.
  Positive is video behind, and `p5` is the most it led.
- `video_recover_ms`: after each rise in the rate, until video first played two seconds without a
  freeze; one that never did before the next change lasts to it.
- `video_downgrade_ms`: after each fall that leaves no room for the rung playing plus audio, until the
  first picture of a rung that fits. A lower rung that still overflows the link does not end it, and
  one that never came lasts to the next change.
- `video_upgrade_ms`: after each rise with room for the top rung plus audio, until its first picture.
- `video_switches`: changes of rung between pictures.
- `video_reversals`: oscillation, the most times within one rate step the rung turned back the way
  it came, counted from the rung playing as the rate changed. A clean step has none, however many
  rungs it walks.

A rate change before the graded window voids the row, since nothing measured what it did. The
weekly job runs these rows reporting only. `budgets.json` has no A/V row until seven scheduled runs have
measured one by its note's rule, and an A/V row with no budget would fail an enforced run.

### Native A/V rows

A native A/V row is `moq play --output-video --output-audio`, which paces pictures and sound into files on
the player's own clock, so it needs no display or audio device and runs on any host. What it grades is
read back out of those files (`src/lipsync.ts`) rather than taken from the player: the frame number
painted in each picture says what media it shows, the tone's steps say what media is sounding, and
`video_skew_ms` compares the two at the instant each picture went up. An edge between steps is placed
within 2 ms. A picture beside a skip, or a silence that hides an edge, has no sound to compare with
and counts no skew.

A Y4M file holds one picture size, so the player cannot step down the ladder. The row pins the 500 kbit/s
rung, which `av-bloat`'s 450 kbit/s cannot carry, so its queue fills and video freezes until the rate
returns: its `video_downgrade_ms` always lasts the whole collapse and says nothing. The files carry no
device latency, target, or player counters, so those metrics are unmeasured.

## Diagnosing live rows

Every browser sample includes the current PROBE RTT and receive estimate, Sync's network buffer,
the selected video rendition, and the selected audio rendition's advertised jitter and delay. These distinguish a target increase caused by the
transport from one declared by the publisher. The final page environment keeps the full audio
configuration.

`--capture` also writes `<tag>.arrivals.ndjson`: `[at, timestamp, group, duration]` on the same viewer clock as
`<tag>.ndjson`, before the container orders or skips groups. The observer shares the player's
connection and track, priority, and subscription max delay (the delay plus the stretch, as the
decoder asks, not the target), so it adds no upstream subscription demand and still sees a frame later than
the target.
Groups drain concurrently, so an earlier stalled group cannot hide a later arrival. Capture
errors void the row. Capture adds local decoding and recording work; it is off by default and
on in the weekly job so a run preserves the inputs for diagnosis. It also records native main-thread
long tasks in `<tag>.longtasks.json`, on the same viewer clock. `--trace` implies capture and adds a
Chromium GC timeline in `<tag>.trace.json` and sampled CPU profile in `<tag>.profile.json`.
Tracing can perturb playback; compare it with a separate
untraced control and never use traced rows to calibrate quality budgets.

To replay a capture, put its arrivals, final environment configuration, and `largest` (the
observer's join, `environment.largest` in `<tag>.page.json`) into the version 4
`Trace` below, subtract the first arrival's `at` from every arrival and from the last sample's
`at` for the duration, and supply the observed minimum RTT as a diagnostic. A publisher that keys
groups by timestamp never produces the keys between them, so the replay declares those skipped where
one group's media ends as the next begins, as each group's append does on the wire, and leaves a hole
in the media owed. Replay measures the
target from the arrivals and holds the configuration constant; compare the raw samples when it
changed during the live run. The observer only
records frames delivered under the player's maximum age, so a replay cannot recover groups the
transport already discarded.

## Listening

```bash
just test audio-quality --listen --out ~/runs/listen                   # 24 rows, 50 s each, about 25 min
just test audio-quality --listen --clips speech --profiles congestion   # one clip, one profile
```

The tone rows grade glitches; `--listen` records what each player rendered of real audio so a person
can hear what the glitches sound like. Two [clips](clips/README.md), conversational speech and
music with drums and sustained chords, loop through an Opus publisher into the same relay and
shaper, and both players play them:

| Profile | Path | Publisher |
| --- | --- | --- |
| `near-zero` | untreated | as is |
| `congestion` | bufferbloat: 1 Mbit/s behind a 1 s queue, 16 kbit/s from 25 s to 26.5 s | as is |
| `evict` | the same congestion | a 500 ms max age, so the relay drops what the queue holds longer |
| `drift-slow`, `drift-fast` | untreated | its media clock 0.1% slow or fast against the wall clock (`ffmpeg -readrate`) |
| `bluetooth` | untreated, browser only | as is; the viewer mutes for 2 s every 6 s, and each unmute wakes a simulated Bluetooth sink |
| `ptt` | untreated, speech only | the browser publisher's microphone, pressed for 3 s and released for 1.5 s |

The browser row records from its output tap (`driver.ts --record`), before the player's output
gain, so the `bluetooth` row hears the resume but not the gain's ramp; the emitter's own transitions
are covered after the gain by `src/emitter.test.ts`. The native row records the private null sink's
monitor (`native.ts --record`), what the device played. Every row is recorded, never graded, and
a row whose player failed, whose recording is missing, or whose shaper profile never acted fails
the run rather than joining a comparison.

Headless Chromium has no Bluetooth sink, so the `bluetooth` row simulates one (`src/page.ts`):
while unmuted, the context reports 250 ms more `outputLatency`, and `getOutputTimestamp` places
what sounds now 250 ms earlier to match, as an A2DP sink waking on unmute does. The driver fails
the row unless its samples saw the latency rise and fall. The native player opens a null sink
whose latency is its own, so it has no such row. The transitions are unit tested in both players (`js/watch/src/playback.test.ts`,
`rs/moq-audio/src/playout/tests.rs`), and [`playout-macos`](../interop/README.md#audio-playout-on-real-devices)
plays real outputs.

The `ptt` row (`ptt.ts --clip`) is the push-to-talk lane's page with the speech clip as Chromium's
fake microphone: the publisher's voice gate and each release declare silence, so both players play
it as the shipped path does, comfort noise included. Its reference is not the clip but what the
publisher's encoder took in, placed on the media clock, so a listener hears the presses and the
voice gate's own pauses in the reference too.

`listen.ts` then aligns each recording to its reference by cross-correlation: a clip row 5 s past
first audio, cut from where the clip starts over, so every file in a trial starts on the same
sample of the clip; the `ptt` row where the publisher's first two presses play. Every file in a
trial is cut to the same length, up to 30 s, and their gated loudness matched (a file too quiet to
measure keeps its level). It writes `listen/<clip>/<profile>/` WAVs under opaque names,
`listen/metrics.json` mapping each name to its source, and `listen/index.html`, a page to open from
disk that plays each trial's files blind, in a seeded shuffle, until revealed. Each file reports
the click detector's clicks and buzz, its time under -60 dBFS, the gain applied, how well it
matched the reference, and the player's own underruns, skips, and trimmed audio. The clean clip is
the detector's control: a click found in it fails the run. A listening run keeps its directory
even when it passes, and prints the page's path.

### Perceptual scores

`--listen` builds Google's ViSQOL v3 CLI with Nix on demand. Both players' looped
speech and music rows use the full-band audio model. The listening decoder converts
the recording to 48 kHz first, including 44.1 kHz output. Push-to-talk has a
different, intentionally gated reference and stays a listening trial.

The Nix package runs the upstream full-band conformance suite. With Google's
SVR model and search radius 60, `visqol-rs` 0.4.1 in 32-band full-band mode
scored the 24 kbps AAC contrabassoon sample 4.093 against Google's 2.347.
The reference CLI avoids that discrepancy. A segment scoring error leaves
that segment out of coverage and reports a tool failure after writing the
listening page and other results.

Open the blinded page before reading `grade.md`. The report gives duration-weighted
MOS-LQO and coverage. `listen/visqol.json` preserves each segment's score, start,
duration, reference offset and correlation. The scorer excludes observation intervals
where skips or trimmed time changed, finds the clip offset again after each jump,
and lets ViSQOL realign patches through time stretch. The browser tap records the
render frame where capture began. For PulseAudio the monitor starts before playback,
so the last device pull estimates the offset from the end of the recording.
Exclude an extra sampling interval plus device latency on both sides of a native jump.

Coverage divides scored duration by export duration plus skipped media. Intervals
too short for ViSQOL's first patch (960 ms) stay unscored. Missing scores read
`n/a`. Keep the tone skip and trim budgets for time lost and use the listening
trials for natural pauses. An optional `mosFloors` object in `budgets.json` maps
listening row names to inclusive lower bounds. No floors are set. Even under
`--enforce`, these comparisons only inform listening calibration.

## Clicks

[`src/clicks.ts`](clients/js/src/clicks.ts) finds audible discontinuities in rendered PCM, two
ways. A click is a lone spike in the signal's second difference standing 16 times above the
residual on both sides of it: a hard cut, a skipped part of a period, or a zero-filled hole, while
a drum attack or consonant keeps the residual raised after it and a 64-sample fade stands about 8
times above. A buzz is the residual's energy folded onto a render quantum (128 samples), each
period weighted alike, dipping more than 70% at the same phase every period across 64 of them:
comfort noise faded every quantum, which sounds as a 375 Hz buzz at 48 kHz. Seeded noise, tones,
chords under drums, de-click fades, and the two real clips read clean; deliberately broken
fixtures (hard cuts at any phase, partial-period skips, per-quantum fades) read as broken.

The tap runs it live on every row, and the replays on their rendered quanta, as `clicks` and
`buzz_ms`, reported but not budgeted. `src/playout.test.ts` runs it on what the browser player
renders, and `src/emitter.test.ts` after its output gain. Each known discontinuity is a
`test.failing` naming the fix that must flip it to a plain assertion: playback starting unfaded, a
frame missing inside a group played as unramped zeros, a declared silence held between buffered
utterances re-fading its comfort noise every quantum, and mute or pause disconnecting the output
before its fade.

## Push-to-talk

```bash
just test push-to-talk
```

This separate, roughly nine-minute run drives the shipped publish and watch elements in one Chromium
page, and the native `moq play` as a second listener. Both elements keep their defaults: Opus with
20 ms frames, and `delay: "auto"`. A tone loops through the fake microphone, dipping briefly twice a second so the publisher's voice
activity detector reads it as speech rather than background. A release
mutes the publisher, which sends nothing until the next press while its rendition stays enabled,
so the listener keeps its subscription and plays comfort noise in between. After warmup and a
mute, it measures 22 presses,
alternating two and three seconds: the first after the warmup's five-second mute, seven with no
intervening wait, seven after five seconds, and seven after sixty seconds. Both elements reach a
local relay directly over WebTransport, with no shaping, loss, or queueing, so every millisecond
measured belongs to the media pipeline rather than the path.

The native listener, `moq play --video off --delay 300ms --metrics native.ndjson`, joins on its own
WebTransport session to the same relay while the publisher talks, plays into a private null sink
([`../lib/pulse.py`](../lib/pulse.py)) as the [native rows](#native-rows) do, and must exit cleanly
on Ctrl-C. It is held to the same correctness checks as the browser. Its metrics add what
a mute needs: `utterances`, the media timestamp each resume after a declared silence starts from,
and `comfort`, the device time filled with comfort noise. Each press must resume on its head frame's
timestamp, so a lost head (which would resume one frame later) fails. The native clock is placed on
the page's by those resumes, each less its head's container write. Each separated press's mute,
from its release to the next press, must play comfort noise. Its gaps and stalls from the first
press on are counted and reported. Each press in `summary.json` carries its `native` result
beside the browser's, and `native` sums them.

`presses.json` records captured chunks at each press, WebCodecs encoder and decoder inputs and
outputs, container writes, frame arrivals before reordering, and audible output onsets. Publisher,
receiver, and worklet observations share the page's monotonic clock. A listening worklet detects
each output onset above -40 dBFS, which clears the comfort noise (at most -60 dBFS RMS). Its render time is mapped through the context's render clock, read with
the page clock when the port message lands, so a late message moves neither boundary; its projected
output comes from `getOutputTimestamp`. This measures the browser's projected device output, not
acoustic output from a physical speaker. Zero-gap presses can remain continuously audible, and a
later onset can belong to the preceding utterance. Their audible latency is always null. Only
separated presses have an identifiable onset.

`summary.json` matches inputs, outputs, writes, and arrivals by media timestamp, so a late arrival
is still attributed to its utterance. The command checks pipeline completeness and reports latency,
underruns, and stalls without gating them, since zero underruns is not a goal. It refuses missing encoder inputs,
a head that never reaches the listener or never decodes, submitted frames that never encode or reach the container, written frames that never reach
the listener, reopened capture, a new encoder (a probe or a rebuilt codec) or subscription, a mute
that disables or drops the rendition, and separated
utterances with no audible output. It also fails on a broken driver or invalid capture.

For each separated press, `delivery` is the slowest of the utterance's frames that arrived before its onset, measured
from that frame's first sample (its media offset after the press). `playout` is what remains of the
render onset after the press and that delivery, and `output` is the projected device output after
that onset. `onset` is the press to the render onset, everything but the device's own output. `path` follows the head frame from the press to projected output in parts that sum to
it: `capture` (worklet delivery and framing, after the media the frame still needed),
`packetization` (that media, placed on the media clock by the newest chunk captured before the
press), `encode` (codec and container write), `network` (write to arrival, through the relay),
`decode` (arrival to decoded PCM), `jitter_buffer` (the head's PCM to the first PCM that fills the
playout delay in effect as it lands, which each press reports as `delay`), `render` (that PCM to the render onset: the worklet hand-off and the context's
render callback), and `device`, as the stages below name them. The onset is placed on the render
clock, which a context rendering in large callbacks runs up to one callback ahead of the page, so
there `render` can be negative and `device` larger by as much. `spread` is how far an utterance's frames
stray from a steady arrival: the latest arrival relative to its media timestamp minus the earliest,
which on this ideal path is the capture graph's cadence and what `"auto"`'s jitter estimate measures.
`latency`, `path` and `delay` give each one's min, median and max.

The command prints `latency`, `path`, `delay`, the completeness counts, `playback`'s underruns and
stalls, and `native`, and keeps its run directory even when it passes (set `HARNESS_KEEP=0` to drop it). Nightly runs it and keeps the raw evidence
alongside the audio quality rows.

## Traces

The shaper's profiles are synthetic. [`traces/`](traces) holds real arrivals, and one derived from
them, each graded as a `replay` row whose profile is the file's name:

| Trace | Recorded from |
| --- | --- |
| `relay-bbb` | the public relay's `bbb.hang`: one AAC frame per group, flushed in bursts of about seven, the flush-span shape #3477 measured, from before `moq import ts` grouped each PES |
| `local-aac` | this harness's AAC publisher through a local relay, from before it grouped each PES: the shallow control |
| `relay-mic` | `<moq-publish>` through the public relay: a real microphone with `--mic-broadcast` (the checked-in one is Chrome on a MacBook Air, its built-in microphone), otherwise headless Chromium's fake capture device |
| `bursty-aac` | a nightly `bursty` AAC row's capture, from when the publisher sent each frame as its own group: each flush delivered newest first, which kept the player re-stalling until the estimator measured reordered frames |
| `relay-mic-rtt40` | a page playing a real microphone (Chrome on a MacBook Air) through the public relay with 40 ms of added round trip: the steady-state re-stalls time stretch must remove |
| `relay-mic-stall` | `relay-mic` with nothing arriving from 15 s to 16.5 s, then the held frames trickling in oldest first at twice real time until they meet live arrivals at 18 s: the stall a congested path causes, longer than the target, with its backlog arriving late |

A trace is a [`Trace`](clients/js/src/schema.ts): the catalog's audio rendition, the smallest
PROBE round trip the session saw, the publisher's largest group at tune-in, how long it observed, and every frame's `[at, timestamp, group, duration]`,
with `at` on the viewer's clock and `duration` in ms. Duration comes from the container's sample
metadata, the Opus packet TOC, or the codec's fixed sample count. Capture refuses a frame whose
duration cannot be determined; timestamp gaps never stand in for missing packet payloads.
`record.ts` stamps a frame as it comes off its group's stream, the way `Container.Consumer`
receives it, with the same transport, container, and codec-duration readers over WebTransport. It stamps before the consumer's in-order delivery, whose waits and skips depend
on the delay, so the replay decides those again.

`replay.ts` plays a trace through the player's own `Container.Consumer` and ring on a simulated
clock ([`js/watch/src/audio/replay.test-util.ts`](../../js/watch/src/audio/replay.test-util.ts)), whose consumer reads
the groups through an ordered reader and observes every arrival through a second subscription, as
the browser player does, at the "auto" delay a
real `Sync` resolves from the playout target that consumer measures, and reads each quantum through
the tap's classifier. The consumer makes the player's group ordering, max delay skips, and
discontinuity resets again at that delay, and the ring follows the delay as it moves; a group's stream is taken to finish with its last recorded frame. Each
quantum renders through the worklet's own step (`js/watch/src/audio/renderer.ts`), fades and comfort
noise included: the worklet's own count says what the ring left missing, and the rendered quantum
what was heard and how it clicked. Every
frame plays for its recorded encoded duration, so missing packets stay missing audio even when
most frames never arrive. The target's codec term follows delivered packet durations, as the
decoder's does. Rendering runs to the end of the observation, so an outage after the last arrival is heard. It
writes the same samples a page does, so `analyze.ts` reduces both alike, and the shaper, transport,
and clock checks have nothing to void. Decoding is taken as instant. A replay is deterministic, so
its budgets are exactly what it measured.

The ring time-stretches live and buffered playback as the page's does, on a seeded speech-like signal
rather than the decoded audio: syllables of 120 to 300 ms glide a 90 to 220 Hz fundamental under a
varying level, with pauses between some held above the silence classifier and no sample exactly
zero. A frame starting within 1 ms of where the previous one ended continues it, as a decoder's
output does, even where the container's clock rounded its timestamp (MPEG-TS's 90 kHz). A seam therefore removes one speech-length pitch period, so a replay's catch-up after a stall
moves at the pace speech would, not a constant tone's 2.5 ms a window.

```bash
just test audio-quality-record                        # the three recorded lanes, 35 s each, needs the network
just test audio-quality-record --lanes relay-bbb
just test audio-quality-record --lanes relay-mic --mic-broadcast <name>
```

`--mic-broadcast` records `relay-mic` from a broadcast already publishing audio on the public relay's
`anon` path, such as the demo's publish page pointed at `https://cdn.moq.dev/anon` with a real
microphone, instead of publishing Chromium's fake capture device. Name the browser and device in
the trace's `source` before checking it in.

Version 4 adds `largest`, the publisher's largest group as the subscription began, which a wire
subscriber learns from the publisher's answer. The replay no longer reads it: its consumer observes
every arrival, the join's backlog included, through its second subscription. The recorder and the `--capture` observer read it the way
`js/hang`'s consumer does: once the track's info or first group shows the subscription established
and its start resolved, so a cached group racing the answer, or live groups landing after it, do not
set it. No earlier recording kept the answer, and re-recording needs a person at the microphone and
would move every other column of the baseline, so each checked-in trace derives it: the newest group
whose first frame's media timestamp plus the trace's lowest lag (the smallest `at - timestamp`) falls
at or before the first arrival, the live edge as the first frame arrived. Its `source` says so. For
`relay-mic-rtt40` that is group 8994, where its first arrival is the stale group 7499 and the relay's
backlog reaches about 9047.

Version 3 adds per-frame durations. The AAC-LC recordings made before that field existed retain
their arrival clocks and use the codec's fixed 1024 samples per frame. The Opus `relay-mic` recording
is a real microphone captured with `--mic-broadcast`, with its packet durations retained. The
recorder's own path had a 2 ms round trip, so it carries no added RTT.

Recording is by hand: the public relay and a browser publisher are not something a nightly run
should depend on. Re-measure the replay budgets after re-recording. The recorder asks the relay for
ten seconds of backlog so a late group is kept, which makes a trace's tune-in heavier than a
player's; the warmup excludes it from the grade. `bursty-aac` is not recorded here: it is a nightly
capture converted by the recipe [above](#diagnosing-live-rows), and `relay-mic-stall` is `relay-mic`
with the rewrite its `source` names, so re-recording `relay-mic` redoes it.

## The metric contract

[`clients/js/src/schema.ts`](clients/js/src/schema.ts) is the contract. The page emits `Sample`s,
[`src/analyze.ts`](clients/js/src/analyze.ts) reduces a row to a `Summary`, and `grade.ts` reads that
against the budgets. `moq play --metrics` emits the same `Sample`s, so a native row is comparable by
construction, as is any other lane that emits the same `Summary`.

**Units.** Every duration is milliseconds as a float, every count an integer, every share a fraction
of 1. Samples missing at the device rate are converted to ms before they reach a summary.

**Clocks.** Every timestamp is taken on a named clock and reduced to `viewer`, the page's monotonic
`performance.now()`, before any two are subtracted:

| Clock | What | Reduced to `viewer` by |
| --- | --- | --- |
| `viewer` | `performance.now()` | nothing: it is the reference |
| `render` | the `AudioContext` frame clock | offset and rate fitted from paired readings every 250 ms |
| `media` | the publisher's timestamps, through the stream | rate fitted; the offset is unknowable from the viewer |
| `publisher`, `relay` | other processes | an offset measured NTP style over the session, uncertain by half a round trip |

Nothing in this lane carries a publisher or relay timestamp yet, so the stages that need one are
reported as unmeasured rather than guessed. A render clock more than 1% off the viewer's voids the
row: it is a throttled or stalled context, and everything counted on it would be wrong.

**Aggregation.** A budget key is `<metric>_<aggregation>`: `total` over the graded window,
`per_min` (the total over the window's minutes), `p50`/`p95` (nearest rank over the window's
samples), `max`, `share` (of the window), or `last`. So "underruns: 3" and "underruns: 3/min" are
different keys and are never graded against each other.

**Counters.** The page fans a listening AudioWorklet out from the player's output node. The
player's render worklet reports, each 128-sample quantum, how many samples its ring owed and did not
supply (none while held or in declared silence), to a measuring worklet in the same AudioWorklet
global scope, so the tap counts what went missing even where fades and comfort noise rewrote the
output. The player's own count, which its stats panel shows, is read alongside:

- `player_underruns`: `audio.out.stats.underruns`, each time the ring ran dry mid-playback and
  re-stalled to wait for a cushion, plus each quantum it filled only part-way. The tap files the quanta after a
  run-dry as stalled time, so `underruns` leaves those out and this counts them. Unset natively.
- `player_skips`: `audio.out.stats.skips`, each jump that dropped buffered audio rather than playing
  it faster. Speeding up is not a skip. Natively, each skip of the ring past its bound, and each
  run of consecutive frames a full ring refused.
- `underruns`: quanta the ring filled only partly, or not at all, while playing.
- `short_quanta`: the underruns that were partly filled: the ring ran dry part-way through.
- `underrun_episodes`: maximal runs of consecutive underruns, one audible gap each.
- `underrun_ms`: the missing audio, summed, and the longest episode as `max`.
- `trimmed_ms`: `audio.out.stats.trimmed`, the media those `player_skips` dropped unplayed,
  including the zeros filling a network gap; neither player counts its opening silence, declared
  silence, or comfort noise. It never counts an accelerate. Media the
  subscription skipped before decoding, a group past its age budget, is a gap in the timeline, not
  a trim, in either player.
- `accelerated_ms`: `audio.out.stats.accelerated`, the media the time stretch removed by
  playing faster. Inaudible by design, so it is reported rather than budgeted.
- `clicks`, `buzz_ms`: what the [click detector](#clicks) found at the output, from the tap.
  Reported rather than budgeted until the playout fixes remove the known discontinuities. Unset
  natively.
- `stalled`: the share of the window the ring spent stalled, refilling rather than playing. A gap
  that starts within 60 ms of a stall is that stall, and is not an underrun.
- `silence`: the share of rendered quanta under -60 dBFS at the output, whatever the cause.
- `target_ms`: the resolved playout delay (`sync.out.delay`).
- `av_lag_ms`: how far the audio sounding at the speaker trails the shared clock video plays from
  (`sync.now()`), sampled while playing. The browser's playhead (`audio.out.timestamp`) is the one
  sounding as of its last report, projected at the wall rate to the sample. Audio and video keep separate clocks that align once the delay covers the
  arrivals, so this is the latency audio adds beyond the target: positive is audio late, negative
  early. Its `p50` is where audio rests, so latency spent to buy fewer underruns shows there; its
  `p95` includes audio trailing through a stall. Natively, the presentation clock `moq play` paces
  video from (`sync::Consumer::position`).
- `recover_ms`: the longest stall or excursion until audio plays within one codec frame of its
  recent rest (median lag over the preceding 5 s, excluding disturbances) or within 5 ms of the
  shared clock (added in summary version 2). The stretch leaves that half hop alone, so audio can
  settle there indefinitely. Budgeted on every browser and native row with a 1100 ms hiccup.
- `converge_ms`: from first audio to the last time the target moved more than one 20 ms bucket from
  its final value.
- `render_load`: Chromium's render capacity, the share of each quantum's budget the graph used.

Every row discards the first 5 s after first audio, which is the tune-in rather than the steady
state; `converge_ms` grades the tune-in instead.

**Stages.** An end-to-end delay splits into exclusive spans, each defined by its two boundaries:
`capture`, `encode`, `publish_flush`, `network`, `jitter_buffer`, `decode`, `render`, `device`, and
the named remainder `unaccounted`. The identity is `sum == end-to-end` within the larger of 2 ms or
2%. This lane measures `jitter_buffer` (the resolved target) and `device` (`outputLatency` plus
`baseLatency`) on the viewer, and reports the publisher's declared `publish_flush` without summing it
with them. No clock spans the whole path here, so `end-to-end` is null rather than an identity that
holds by construction.

## Void rules

A row that cannot be trusted is void, reported rather than graded, and fails an enforced run. A
replay row crosses no shaper, so the `shaper` void does not apply to it.

| Void | Why |
| --- | --- |
| `shaper` | It exited nonzero (a configured impairment never acted), left no report, or forwarded nothing to the player. |
| `transport` | The session negotiated something other than WebTransport. |
| `clock` | The render clock (the AudioContext's, or the native device's) was unreadable or ran more than 1% off the viewer's from first audio on. |
| `window` | No audio after the warmup, or an A/V row's rate changed before the graded window began. |
| `video` | An A/V row put up no picture in its graded window. |
| `ladder` | An A/V row's catalog advertised no video, or a rung or the audio has no bitrate from the catalog or `ladder.json`. |
| `driver` | The player never reached a session and first audio within 20 s, failed mid-row, did not exit cleanly on Ctrl-C (which includes `--metrics` falling behind its device), or the driver threw. |

## Budgets

`budgets.json` holds a ceiling per graded key per row, keyed by the whole row: runtime, codec, rate,
and profile. Under `--enforce` a run fails on a breach, a budgeted key the run left
unmeasured, a void row, or a row with no budget. Tightening a ceiling is a visible diff; loosening
one needs a reason in review. The file's `note` says how the current ceilings were measured: the
browser and native rows come from seven clean scheduled nightly runs, not a developer machine.

The weekly `Audio quality` job runs the browser rows under `--enforce` and the native rows reporting
only, until native congestion's A/V lag p95 and native Opus step's return to the clock hold their
ceilings on every run, as the budget note records. It keeps every run directory for 45 days as the
`audio-quality-run` artifact, including each process's log, the shaper's counters, every row's raw
samples and summary. The
replays run under `--enforce` in `just ci` on every diff that touches the player's packages
(`js/watch`, `js/hang`, `js/net`, `js/signals`, `js/clock`) or the harness (`test/audio-quality`,
`test/lib`, `test/justfile`), so they gate every merge, and again nightly on `main`. A replay row
fails when it moves in either direction: a change that moves one updates `budgets.json` to what it
now measures in the same PR, so run `just test audio-quality --replays --enforce` before pushing one.

The grade follows the player's model: audio rests on the shared clock, trails it through a stall,
and catches up after. So every row budgets the steady-state lag (`av_lag_ms` p50) and the audio the
player dropped (`trimmed_ms`, `player_skips`), while lag through a stall (`av_lag_ms` p95) and
underruns are ceilings with measured headroom, never zero. Every browser and native row also budgets
how long audio takes to return to the clock after a disturbance (`recover_ms` max). When a change moves a replay row, a
steady-state lag that rises or audio the player trimmed is a regression to fix rather than budget;
a p95 lag that rises through a stall, or an underrun count that moves, is re-measured in.

## Layout

```text
run.sh                 builds, starts the relay and publishers, runs each row behind the shaper
../lib/pulse.py        the native rows' private PulseAudio null sink
record.sh              records traces/, by hand
clips/                 the listening lane's speech and music, with their licenses
relay.toml             anonymous relay, self-signed cert
profiles/              the A/V rows' shaper profiles
ladder.json            the sizes and rates the A/V rows encode
budgets.json           a ceiling per metric per row
traces/                recorded arrivals, one replay profile each
clients/js/
  index.html src/page.ts   the watch element, driven from the query string
  src/probe.ts             samples its public signals every 250 ms
  src/tap.ts               the listening worklet (tap-worklet.ts, quantum.ts)
  src/schema.ts            the metric contract
  src/analyze.ts           samples to a summary, unit tested
  src/clicks.ts            the click and buzz detector, unit tested on seeded and real fixtures
  src/video.ts             the A/V rows' pictures to their video metrics, unit tested
  src/lipsync.ts           what a native A/V row's files show and sound, unit tested
  driver.ts                one row in headless Chromium, and its void checks
  native.ts                one row of `moq play --metrics`, and its void checks
  native-av.ts             one row of `moq play` into files, and its void checks
  recorder.html mic.html   the recorder and the microphone publisher (src/recorder.ts, src/mic.ts)
  record.ts                one trace in headless Chromium
  replay.ts                the replay rows, written as a page's samples
  listen.ts                a --listen run's recordings to aligned WAVs and a blinded A/B page
  analyze.ts grade.ts      the summary per row, then the table and the verdict
```

## Attribution

The harness is the reporter's, from #3477: fperex built it on their fork `fperex/moq` (branches
`debug/rt-audio` and `debug-findings-solution`), with the black-box probe, the analyzer's per-minute
normalisation, the Playwright matrix over `moq-shaper`, the budget file graded under `--enforce`, and the
nightly job. The harness and opt-in shaper features preserve that author's credit. The player and estimator
changes remain separate: the underrun count comes from a tap on the output, read alongside the player's own counter, and
the profiles now include the fork's batch, step, and order-preserving jitter treatments.

## Not covered

Safari and Firefox, native playback on macOS and Windows devices, and perceptual scoring: the
grade is glitches and latency, not an opinion about how it sounds or looks; `--listen` leaves the
opinion to a person. A real microphone is covered
only by the hand-recorded `relay-mic` trace, not by any live row; `--listen`'s `ptt` row uses a
recorded clip as Chromium's fake microphone, and its `bluetooth` row simulates the sink.
