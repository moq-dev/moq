# Fuzzing moq-hls

Coverage-guided fuzzing of both gateways:

- `playlist`: the HLS importer on a source outside the relay: the master and media playlists,
  their byte ranges and init maps, and the fMP4 segments they list, over two passes of a live
  import.
- `hls_export`: the HLS and DASH export of a hostile publisher's broadcast: its catalog, media
  timestamps at any of four timescales, and a root clock up to the end of the wall clock's range,
  read back as playlists, a manifest, and recorded segments while it publishes and after it ends.
- `hls_media`: a media playlist rendered from arbitrary segments: durations, gaps,
  discontinuities, reconfigured inits, a request's query, and program date times up to the end
  of the wall clock's range.

```bash
cargo install --locked cargo-fuzz
just rs fuzz playlist
```

Extra arguments pass through to libFuzzer, so `just rs fuzz playlist -- -max_total_time=300`
bounds a run. Nightly's weekly `fuzz` suite runs each target for five minutes, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target bodies are not in the shims in `fuzz/fuzz_targets/moq-hls/`; they are in `moq-hls`'s
`fuzz` module (`src/fuzz.rs`, with `src/import/fuzz.rs` and `src/export/fuzz.rs` for each
gateway's private steps), so `just check` replays them on the pinned stable toolchain. Each runs
under `moq_mux::fuzz::run`, which bounds the heap an input allocates; the shims and the crate's
test binary both register moq-mux's counting allocator, so `just check` enforces the bound on
every seed and regression too.

A `playlist` input writes its files into a fresh scratch directory of its own and imports it
through a `file://` URL. Its fetches may open only the files it wrote, so a playlist naming any
other path reads none of the host's, and an input replays the same anywhere. An `hls_export`
input publishes into an in-memory broadcast on a manual clock, and drives the export's
`Driver` and a recording cursor per rendition until nothing wakes them, so it replays the same
anywhere too. A cursor that fails gives up rather than retrying the same media, and the records
may ask for at most eight playlist renders, since each costs as much as the playlists list: both
keep an input's work linear in its length, as the heap bound requires.

`just rs fuzz` regenerates `fuzz/seeds/<target>/` from `moq_hls::fuzz::seeds()` before each run:
live playlists over moq-mux's fMP4 fixture that grow and end, by byte range, by file, and with a
separate audio rendition; a VP8 and Opus broadcast, plain and with its root clock at the wall
clock's last second; and media playlists with gaps, discontinuities, a reconfigure, and program
date times at the end of the wall clock's range. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling `cargo fuzz`
directly.

moq-mux's `fmp4` target covers the segment parser alone, and its `mux_export` the fMP4,
Matroska, and FLV exporters; these cover the playlists (m3u8-rs) and what each gateway does with
them.

## What the targets assert

The framing is documented on each `moq_hls::fuzz` function. Beyond "does not panic":

- `playlist`: every rendition the catalog lists is a track the broadcast publishes, after each
  pass, and an import whose playlists all ended finishes.
- `hls_export`: the master and every media playlist parse as HLS wherever a record asks, at
  the live edge, and once the broadcast ends.
- `hls_media`: the playlist parses as HLS, listing every segment, the media sequence, and the
  end list as given.
- The heap stays within `moq_mux::fuzz::run`'s bound.

## When something fails

Fix the bug, then commit the input under `regressions/<target>/`, which
`fuzz::tests::regressions` replays as part of the normal test suite. `regressions/hls_export/`
and `regressions/hls_media/` start with the inputs that put a program date time at the end of
the wall clock's range, where adding a segment's duration once panicked.
