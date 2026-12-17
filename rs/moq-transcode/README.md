# moq-transcode

Just-in-time live transcoding for hang broadcasts.

Consume a source broadcast, publish a derivative broadcast next to it: the
derivative catalog advertises derived renditions (rungs) of the source video plus
relative references back to the source renditions, so a player picks from the
combined ladder and the transcoder never proxies what it doesn't re-encode.

Nothing is encoded until someone asks, Cloudflare-style just-in-time per rung:

- **Subscribe** through the live edge to start live encoding. Before a rung
  sees its first source group, use a live join or an open-ended range.
  Active rungs share one source subscription and decoder. Set `Config::linger`
  to keep encoding across brief gaps in live demand. A session budget disables
  linger. Track-info queries, specific group fetches and past-only subscriptions
  never extend it. After linger, the rung finishes its open group unless it goes
  eight seconds without a decoded frame. Then it aborts the unwatched group
  and releases the session.
- **Fetch** a specific group and the transcoder fetches that same group from
  the source and transcodes just that group. If every caller leaves before the
  request is accepted, nothing is encoded. Output groups mirror source group
  sequence numbers 1:1, so group N of every rung is the same content as source
  group N and rendition switches land cleanly.

The codec work is [`moq-video`](../moq-video): hardware where available (NVDEC +
NVENC on Linux, VideoToolbox on macOS, Media Foundation on Windows), openh264 as
the H.264 software fallback. H.264, H.265, and 8-bit 4:2:0 AV1 source renditions
are eligible when a matching decoder is available. NVDEC can decode and scale in
hardware and pass CUDA frames directly to NVENC. macOS also resizes on the GPU. Windows
uses the Direct3D11 video processor by default; set
`Config::output` to `Output::Cpu` to decode to CPU pixels and resize
there.

The features mirror `moq-video`: `nvidia` is on by default and the `openh264`
software fallback is opt-in, so a GPU-less host needs `--features openh264` to
encode at all. A software-only build can use
`--no-default-features --features openh264`.

## Library

One entry point: `run(source, output, config)`. The caller owns session setup
and where the derivative is announced; the transcoder only fills the output
broadcast.

```rust
let mut config = moq_transcode::Config::default();
// The derivative is announced at `<source>/transcode.hang`, so the source
// renditions are referenced through its parent.
config.source = Some(moq_net::path::Relative::new(".")?);

// Dropping the route withdraws the derivative, so hold it while the transcoder runs.
let route = origin.route(format!("{path}/transcode.hang"), RouteOptions::default())?;

moq_transcode::run(source, route.broadcast().clone(), config).await?;
```

Rung sizes measure the coded frame's short side: a 1080x1920 source produces
720x1280 and 360x640 rungs, while catalog rotation is preserved. Rungs never
upscale. A same-size rung must undercut a known source bitrate or convert
interlaced video to progressive video. An unknown source bitrate drops no rung
below the source picture. When the source catalog declares no frame rate, rungs
encode at 30 fps, and the transcoder measures the rate once from the first
second of whole groups its live decode reads. It lists the measured rate on the
source reference and the rungs; a rung keeps its track when the measure matches
the rate it already encodes at, and is replaced under a new name otherwise. A
declared value always wins, and the bitrate is never measured.

`Config::deinterlace` defaults to `Deinterlace::Auto` (`moq transcode --deinterlace auto`).
It uses the catalog, H.264 sequence headers and decoder flags to detect fields,
keeping one frame per input frame at the original timestamp. NVDEC filters before
scaling. Other decoders that return fields use a CPU filter that keeps the top
field and interpolates missing rows before sharing the frame. OpenH264 and VA-API cannot
open sources advertised as interlaced. Use `always` for combed video marked
progressive or `off` to leave the decoded rows untouched.

`Config::ladder` is a `Ladder`, built from rungs in any order:

```rust
config.ladder = moq_transcode::Ladder::new([
    moq_transcode::Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
    moq_transcode::Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000)),
])?;
```

It ranks them by bitrate, lowest first, so every rung above the lowest has a next lower
rendition. A ladder with no such ranking is an error rather than a guess: two
rungs sharing a bitrate have no lower one, and a rung that costs more without
having a larger short side means bitrate and resolution disagree about which rendition is
below which. Filtering against the source drops rungs but never reorders them.

Use `config.ladder.resolve(&catalog.video)` to preview a fresh transcode without
subscribing or opening codecs. The plan names the source rendition and lists
each rung's bitrate and even coded dimensions. Use `rung.size.pixels()` for
the pixel count per frame. Actual outputs depend on the codecs available on
the host.

## Example

Publish something first (e.g. `moq import capture` from
[`moq-cli`](../moq-cli)), then:

```bash
cargo run -p moq-transcode --example transcode -- \
    --url http://localhost:4443/anon --source my-broadcast
```

The derivative appears at `my-broadcast/transcode.hang`.
