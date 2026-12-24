# Video quality

Encodes and transcodes each corpus clip through `moq-video` and `moq-transcode`,
scores every output frame with [VMAF](https://github.com/Netflix/vmaf) against
its source, and grades each row: a mean or minimum VMAF below the row's floor,
or a GoP boundary that pops past its ceiling, fails it. A regression in an
encoder's quality or a new pop at a keyframe then fails the weekly run, whether
a viewer watches a rung live, comes back to it, or fetches its past groups.

```bash
just test video-quality                                     # every clip and every kind of row
just test video-quality --list                              # what it would run
just test video-quality --clips screen,zoom --kinds encode  # a narrower run
just test video-quality --enforce --host ubuntu-24.04-arm   # fail on that host's budgets, as Weekly does
HARNESS_KEEP=1 just test video-quality                      # keep the per-frame reports and plots
```

Without `--host` the table prints ungraded; with it, every row is compared
against that host's budgets, and only `--enforce` turns a breach into a failed
run. The table is also written to `.tmp/video-quality/summary.md`, so a local
run on any machine leaves a comparison behind and uploads nothing. The whole
corpus takes about 24 CPU-minutes: ten minutes on four cores, a CI runner's size.

## Rows

Every row encodes through `moq-video` on an explicitly named backend
(`--backends`, `openh264` by default), so a missing driver fails the row rather
than falling back. Every scored picture is decoded in software, so the scoring
side does not vary by host.

| Kind | Row | What it scores |
| --- | --- | --- |
| encoder | `encode/<backend>/<clip>` | the clip through `encode::Encoder` at the production defaults for its size (cap, two-second join, low-latency preset), decoded back |
| transcode | `transcode/<backend>/<clip>/<rung>` | the clip published as a high-bitrate OpenH264 source broadcast on an in-process origin, each `moq_transcode` rung of the default ladder subscribed from the first frame and decoded |
| resubscribe | `resubscribe/<backend>/<clip>/<rung>` | the same rungs, each joined at group 1, dropped after two groups, and joined again once its encoder has closed: two cold starts |
| fetch | `fetch/<backend>/<clip>/<rung>` | groups 0 to 2 of each rung, fetched one by one from a transcoder nobody watches, so each has its own encoder |
| splice | `splice/<backend>/<clip>/<rung>` | the last of those fetched groups, then the rung live from a transcoder watched since the first frame, so its first boundary is fetched to live and any later ones are live |

A transcode rung is scored against the source as decoded, not the clip, so the
transcode's loss is separated from the source's, and it is bicubic-upscaled to
the source's size first, per VMAF convention. The source is OpenH264 at four
times the default cap on every host, so a hardware row's rungs start from the
same stream as the software row's. The source is fed no further than half a
second ahead of the slowest rung's decoded output, which keeps the transcoder's
live decode from giving up a group, so a run is deterministic; a rung that
decodes nothing for a second is let one frame further behind, so an encoder's
burst of skipped frames cannot stall it. A rung that still receives fewer groups
than the source fails the row.

The on-demand kinds (resubscribe, fetch, and splice, which the fetch kind also
produces) open an encoder mid-stream, whose rate control knows nothing about the
picture. The steady transcode row of the same clip is what they are held to, so
naming either kind runs that row too.

A frame the encoder skipped has no decoded counterpart and is left out of the
score; the report lists every coded frame and every decoded one.

## Corpus

[`corpus.json`](corpus.json) lists each clip's name, content, geometry, and
where it comes from:

- `synthetic`: an FFmpeg `lavfi` graph generated at run time, cheap and always
  available. `constant` (one flat color) and `screen` (a still screen of flat
  panels and text-like rows) exercise the pop metric's floored divisor; `zoom`
  is detail moving everywhere at once, and `fade` fades a test pattern in and out.
- `open`: a clip anyone may redistribute, stored as lossless FFV1 in the public
  `corpus-moq-dev` bucket at `corpus.moq.dev`, with its sha256, license, and
  attribution. The four `sintel-*` clips are 10 s, 1280x720 crops of
  [Sintel](https://durian.blender.org/sharing/) (CC-BY 3.0, (c) copyright Blender
  Foundation | durian.blender.org): a talking head, a fight, dissolves, and
  scrolling credits.
- `private`: a clip that cannot be redistributed, read from
  `corpus-private-moq-dev` with `CORPUS_R2_ACCESS_KEY_ID` and
  `CORPUS_R2_SECRET_ACCESS_KEY` (see [`infra/README.md`](../../infra/README.md#bootstrapping-the-video-corpus)).
  `--no-private` leaves them out.

A selected clip that cannot be fetched, or whose sha256 differs from the
manifest, fails the run. Fetched clips are cached by sha256 under
`.tmp/video-quality-corpus/`.

A clip with a `step` also gets a `+step` encoder row: the same encode with
every other GoP's decoded luma brightened by that many codes. It is a negative
control, graded against its clean row's ceilings, and the run fails unless they
catch it.

### Adding an open clip

Give the clip an `open.upstream` with the source URL and start time, then cut
it, record its sha256, and upload it (a maintainer action, under their
`wrangler login`):

```bash
python3 test/video-quality/run.py --prepare sintel-face --output sintel-face.mkv
cd infra/corpus && bun wrangler r2 object put corpus-moq-dev/sintel-face.mkv --file ../../sintel-face.mkv --remote
```

`--prepare` seeks, crops, and writes FFV1 with bit-exact flags, so the same
upstream file and the dev shell's FFmpeg reproduce the same bytes. Check a
clip's license before listing it, keep it short (weekly CPU time is a budget),
and leave the source's own logos out.

## Report

Per frame: its VMAF, coded bytes, type (`I` or `P`), the source's mean luma
change from the frame before, and the change the encode added to it. Per GoP:
its frames, bytes, mean and minimum VMAF, and, at every boundary after the
first, both pop ratios. Each row's `report.json` holds all of it beside a
`vmaf.svg` plot of VMAF over the frame sizes, with each keyframe marked.

At each keyframe the harness measures two things:

- the VMAF step: the frame's VMAF against the mean of the up to eight frames before it;
- the flicker: the mean luma `|(enc[i] - enc[i-1]) - (src[i] - src[i-1])|`,
  the change the encoder added that the source did not have.

Each is divided by the median of the same quantity at the row's other frames,
so a ceiling is a ratio that holds across content. Static content can make
that median zero, so the divisor is floored at a just-noticeable change: two
VMAF points and one luma code, the same for every row. A keyframe on a source
scene cut (a mean luma change of at least 20 codes and four times the clip's
median) is reported as excluded and does not count, since quality legitimately
changes there. The row's grade reads the worst counted boundary.

A pop sees only the keyframe, and only against the frames before it. A cold
encoder can also open a whole group low, or spend its rate buffer on the
keyframe and starve the pictures after it. So an on-demand row is also compared
with the steady transcode row, over the frames both show:

- the VMAF drop: the most any group's mean VMAF falls below the steady row's;
- the VMAF dip: the most any one frame does.

VMAF sees no motion at a run's first frame and scores it low, so that frame
counts only when the steady row starts there too. A splice starts later in its
run, so every frame of it counts.

A row's bitrate is over the part of the clip it covers, skipped frames included.

[`analyze.py`](analyze.py) holds the metric and the grade, and
[`analyze.test.py`](analyze.test.py) pins them on rows built by hand; it runs
on every diff touching this directory.

## Budgets

[`budgets.json`](budgets.json) holds, per host, each row's floors (`vmaf_mean`,
`vmaf_min`) and ceilings (`vmaf_pop`, `flicker_pop`, and an on-demand row's
`vmaf_drop` and `vmaf_dip`). Under `--enforce` a run fails on a breach, a row
with no budget, or a negative control its clean row missed. One rule sets them from measured runs:

```bash
just test video-quality --measure run1/summary.json run2/summary.json --host ubuntu-24.04-arm
```

Each floor is the worst run less 0.5 VMAF points (mean) or 1.0 (minimum),
rounded down to 0.1, and each ceiling is the worst run's value times 1.1 plus
0.1, rounded up to 0.1. OpenH264 and VMAF's integer features are
deterministic, so the floors sit close to what was measured. The note in the
file records where each host's numbers came from.

The OpenH264 `zoom` 720p rows carry the loosest ceilings. The steady encoder
overspends on that clip's keyframes, then skips frames to pay for them
([#13587](https://github.com/moq-dev/moq/issues/13587)), so it pops at every
boundary. An on-demand encoder spends less on its opening keyframe, which shows
as a dip below the steady row for the few frames before both settle.

## Weekly

The `Video quality` job in `.github/workflows/suite-weekly.yml` runs every row on
`ubuntu-24.04-arm` under `--enforce`. On `main` it runs in the `corpus`
Environment, which admits only `main`, first reads `probe.txt` from the private
bucket, and includes the private clips; a dispatch on another branch gets no
key and passes `--no-private`. Each row's mean and minimum VMAF and worst pop
ratio join the benchmark table as the `bench-video-quality` source (through
`just gh benchmark-report video-quality`), and the run directory, with every
row's report and plot, is kept as the `video-quality-run` artifact.

## Files

```text
run.sh          builds the codec tool and calls run.py inside a harness run directory
run.py          fetches the corpus, runs each row, scores it, and grades it
analyze.py      the per-frame, per-GoP, and pop reduction, and the grade
analyze.test.py the reduction and grade on rows built by hand
corpus.json     the clips
budgets.json    each host's floors and ceilings per row
```

The codec half is the `video-quality` example in `rs/moq-transcode`
(`encode`, `transcode`, and `compare`), built in release without LTO, with `openh264`.
