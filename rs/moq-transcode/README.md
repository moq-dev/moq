[![Documentation](https://docs.rs/moq-transcode/badge.svg)](https://docs.rs/moq-transcode)
[![Crates.io](https://img.shields.io/crates/v/moq-transcode.svg)](https://crates.io/crates/moq-transcode)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-transcode

Just-in-time live transcoding for hang broadcasts.

Consume a source broadcast, publish a derivative broadcast next to it: the
derivative catalog advertises derived renditions (rungs) of the source video plus
relative references back to the source renditions, so a player picks from the
combined ladder and the transcoder never proxies what it doesn't re-encode.

Nothing is encoded until someone asks, Cloudflare-style just-in-time per rung:

- **Subscribe** through the live edge to start live encoding. Before a rung
  sees its first source group, use a live join or an open-ended range.
  Active rungs share one source subscription and decoder. A linger in
  `Config::lifecycle` keeps encoding across brief gaps in live demand.
  Track-info queries, specific group fetches and past-only subscriptions
  never extend it. After linger, the rung finishes its open group unless it goes
  eight seconds without a decoded frame. Then it aborts the unwatched group
  and releases the session.
- **Fetch** a specific group and the transcoder fetches that same group from
  the source and transcodes just that group. If every caller leaves before the
  request is accepted, nothing is encoded. Output groups mirror source group
  sequence numbers 1:1, so group N of every rung is the same content as source
  group N and rendition switches land cleanly.

The codec work is [`moq-video`](https://github.com/moq-dev/moq/tree/main/rs/moq-video): hardware where available (NVDEC +
NVENC on Linux, VideoToolbox on macOS, Media Foundation on Windows), with
`kodecs-h264` as the default software H.264 decoder and opt-in software H.264
encoding (`openh264` or `kodecs-h264-encode`). H.264, H.265, and 8-bit 4:2:0 AV1 source renditions
are eligible when a matching decoder is available. NVDEC decodes to CUDA frames
and NVENC scales them on the device. macOS also resizes on the GPU. Windows
uses the Direct3D11 video processor by default; set
`Config::output` to `Output::Cpu` to decode to CPU pixels and resize
there.

The features mirror `moq-video`: the default feature set is empty, so add
`nvidia`, `vaapi`, or `v4l2` explicitly for hardware backends. Pure-Rust
`kodecs-h264` H.264 decoding is always enabled, while software H.264 encoding
is opt-in (`openh264`, or the slower pure-Rust `kodecs-h264-encode`). Add
`--features openh264` on a GPU-less host for a software-only build.

## Library

One entry point: `run(source, output, config)`. The caller owns session setup
and where the derivative is announced; the transcoder only fills the output
broadcast. It returns a `RunOutcome`: `Finished` once it has served, or
`NoSource` if the source ended before offering usable media.

```rust
let mut config = moq_transcode::Config::default();
// The derivative is announced at `<source>/transcode.hang`, so the source
// renditions are referenced through its parent.
config.source = Some(moq_net::path::Relative::new(".")?);

// Dropping the route withdraws the derivative, so hold it while the transcoder runs.
let route = origin.route(format!("{path}/transcode.hang"), RouteOptions::default())?;

let outcome = moq_transcode::run(source, route.broadcast().clone(), config).await?;
```

Rung sizes measure the coded frame's short side: a 1080x1920 source produces
720x1280 and 360x640 rungs, while catalog rotation is preserved. Rungs never
upscale. A same-size rung must undercut a known source bitrate or convert
interlaced video to progressive video, unless it is a codec fallback (below).
A source catalog that declares no frame rate encodes its uncapped rungs at 30 fps.

Smaller rungs always cost less than the source. When one is configured at or above a
known source bitrate, all of them are scaled down by one factor: a 720p camera at
220 kb/s gets the default 480p, 360p and 240p rungs at 196, 123 and 59 kb/s. The
factor moves in coarse steps and holds the one in use while it fits, so a source
drifting by a few percent keeps its rungs and their names.
A rung left under 32 kb/s is dropped.

`Config::deinterlace` defaults to `Deinterlace::Auto` (`moq transcode --deinterlace auto`).
It uses the catalog, H.264 sequence headers and decoder flags to detect fields,
keeping one frame per input frame at the original timestamp. NVDEC filters before
scaling. Other decoders that return fields use a CPU filter that keeps the top
field and interpolates missing rows before sharing the frame. kodecs-h264 and VA-API cannot
open sources advertised as interlaced. Use `always` for combed video marked
progressive or `off` to leave the decoded rows untouched.

An idle rung holds no codec by default. A GPU driver opens NVDEC decoders and NVENC
encoders one at a time across every process, so rungs gaining demand together wait for
each other's. `Config::lifecycle` is one policy for the encoders:

- `Lifecycle::OnDemand { linger }`, the default with no linger, opens one per rung with demand.
- `Lifecycle::Limited(sessions)` does too, within a budget shared between transcoders.
- `Lifecycle::Warm { linger }` keeps one open per published video rung, trading GPU memory
  and idle sessions for the wait.

`Config::decoder.pool` is the same trade for decoders, whatever the policy: it reuses NVDEC
decoders between the transcoders sharing the pool.

```rust
config.lifecycle = moq_transcode::Lifecycle::Warm { linger: std::time::Duration::from_secs(5) };
let idle = std::num::NonZeroUsize::new(4).unwrap();
let pool = moq_video::decode::Pool::new(moq_video::decode::PoolConfig::new(idle));
config.decoder.pool = Some(pool);
```

`Config::ladder` is a `Ladder`, built from rungs in any order:

```rust
config.ladder = moq_transcode::Ladder::new([
    moq_transcode::Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
    moq_transcode::Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000)),
])?;
```

It ranks them by bitrate, lowest first, so every rung above the lowest has a next lower
rendition in its codec. A ladder with no such ranking is an error rather than a guess: two
rungs in one codec sharing a bitrate have no lower one, and a rung that costs more without
having a larger short side means bitrate and resolution disagree about which rendition is
below which. Filtering and scaling against the source keep that order within a codec.

A rung can set `codec` (H.264 by default, H.265, or AV1) and `max_framerate`:

```rust
let mut compat = moq_transcode::Rung::new(1080, moq_net::bandwidth::Rate::from_bps(8_000_000));
compat.codec = Some(moq_video::encode::Codec::H264);
let mut low = moq_transcode::Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000));
low.max_framerate = Some(moq_video::FrameRate::new(30, 1)?);
config.ladder = moq_transcode::Ladder::new([compat, low])?;
config.codec_fallback = true;
```

An AV1 rung needs a VA-API GPU that encodes AV1, or a Jetson Orin through `v4l2`.
Since AV1 cannot crop, a VA-API rung is scaled to the nearest size below that the GPU
codes: 852x480 becomes 848x480 on AMD RDNA4 and 832x480 on RDNA3. The catalog carries
the coded size. A host whose encoder refuses a rung, such as a Jetson asked for AV1 from
a source declared full range, leaves that rung out and serves the rest.

Set `Config::codec_fallback` to make every rung in a codec other than the source's a fallback
for players that can't decode the source. Fallbacks skip the bitrate rules, so an H.264
rung can sit at an HEVC source's size and cost more, and they share one
`preference` tier below the source. With the default disabled, codec selection does not alter
filtering. A source
faster than `max_framerate` is divided by the smallest whole number that fits
(60 to 30, 50 to 25 fps): the rung keeps one in that many source frames at its
source timestamp, live and fetched alike. Each group opens on its keyframe, then
keeps every n-th frame in step with the source frame grid, placed by its distance
from the first frame the rung encoded, the keyframe standing in for the next grid
frame when it falls between two. So the rate holds across groups of any length
that span at least that many frames. A source whose longest group
(`sync.interval`, across every track) is shorter leaves the rung out, retiring it at once if it was
serving, and every `active` handle for it, a renamed one included, then reports
no frame rate. Shorter video groups under a longer interval, such as one audio
sets, still run above the cap. Frames are counted, not timed, so a source delivering below its
advertised rate is divided again.

A capped rung is left out of the catalog while the source advertises no frame rate (or zero),
and retires at once if the source's rate changes out from under it. Over MPEG-TS, H.264 and
H.265 advertise one only with their fixed-rate flag set, and interlaced H.264 never does. RTMP
can also advertise one in its metadata.

Rungs are named past the IDs the derivative passes the source through under: a source
rendition called `video/720p` puts the 720p rung at `video/720p.2`.

`Config::audio` lists audio targets, none by default. Each language and label in the source
gets the targets it lacks:

```rust
let mut opus = moq_transcode::AudioRung::new(moq_audio::encode::Codec::Opus);
opus.bitrate = Some(moq_net::bandwidth::Rate::from_bps(96_000));
config.audio = vec![opus, moq_transcode::AudioRung::new(moq_audio::encode::Codec::Aac)];
```

AAC, Opus, AC-3 and E-AC-3 sources decode on every platform through [`moq-audio`](https://github.com/moq-dev/moq/tree/main/rs/moq-audio),
without FFmpeg. Targets keep mono and downmix anything wider to stereo, unless `layout` says
otherwise. With `Config::source` set, a source already in the target's codec serves it, provided
it meets the requested layout and bitrate. An empty ladder (`Ladder::new([])`) opens no
video codec.

Preview a fresh transcode without subscribing or opening codecs.

```rust
let mut options = moq_transcode::ResolveOptions::default();
options.codec_fallback = config.codec_fallback;
let plan = config.ladder.resolve(&catalog.video, &options);
```

The plan names the source rendition and lists each rung's bitrate and even
coded dimensions. Use `rung.size.pixels()` for
the pixel count per frame. Actual outputs depend on the codecs available on
the host.

## Example

Publish something first (e.g. `moq import capture` from
[`moq-cli`](https://doc.moq.dev/bin/cli)), then:

```bash
cargo run -p moq-transcode --features openh264,nvidia,vaapi,v4l2 --example transcode -- \
    --url http://localhost:4443/anon --source my-broadcast
```

The derivative appears at `my-broadcast/transcode.hang`.
