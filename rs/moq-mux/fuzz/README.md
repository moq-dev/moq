# Fuzzing moq-mux

Coverage-guided fuzzing of the media parsers an untrusted publisher reaches: the fMP4,
regular MP4, Matroska, MPEG-TS, and FLV importers (fMP4, HLS, SRT, and RTMP ingest, and
media files), the regular MP4 sample index, the Annex-B and AV1 OBU splitters, the CMAF
fragment decoder, the hang and MSF catalog consumers (catalog subscription), the LOC
frame decoder (every LOC subscriber), the fMP4, Matroska, and FLV exporters serving a
publisher's broadcast (HLS, RTMP play, and `moq export`), and the repair of a crashed MP4
recording (`moq repair`).

```bash
cargo install --locked cargo-fuzz
just rs fuzz fmp4
```

The targets are `fmp4`, `mp4`, `mkv`, `ts`, `flv`, `cmaf`, `annexb`, `catalog`,
`mp4_repair`, `loc`, and `mux_export`. Extra arguments pass through to libFuzzer, so
`just rs fuzz fmp4 -- -max_total_time=300` bounds a run.

Nightly's weekly `fuzz` suite runs every target for five minutes, resumes from the previous run's
minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target bodies are not in the shims in `fuzz/fuzz_targets/moq-mux/`; they are in `moq-mux`'s `fuzz`
module (`src/fuzz.rs`), and the shims also register its counting
allocator. `just check` replays the same bodies on the pinned stable toolchain, bound
included, so a failure found here becomes a regression test that CI runs without anyone
installing cargo-fuzz.

`just rs fuzz` regenerates `fuzz/seeds/<target>/` from `moq_mux::fuzz::seeds()`
before each run. The seeds wrap the crate's media fixtures in each target's framing.
libFuzzer saves discoveries in `fuzz/corpus/<target>/`. Git ignores
both directories. `just rs fuzz --minimize <target>` shrinks only the saved corpus.

Every target is a binary of the one `fuzz/` package at the repository root, its own
workspace so nothing else compiles libFuzzer. Call `cargo fuzz` directly from the root
with `--fuzz-dir fuzz`, after `cp Cargo.lock fuzz/Cargo.lock` so the dependencies resolve
as the root workspace pins them, as `just rs fuzz` does.

## Input framing

- `fmp4`, `mp4`, `mkv`, `ts`, `flv`: a write size byte (0 for the whole input), then the
  container bytes, written in pieces of that size as ingest reads a socket. `mp4` also
  indexes the same bytes through a seekable reader first.
- `annexb`: a selector byte whose remainder modulo 3 picks H.264, H.265, or AV1 and whose
  quotient is the write size, then the stream.
- `cmaf`: a big-endian `u16` init segment length, the init segment, then one moof+mdat
  frame.
- `catalog`: a selector byte whose low bit picks the hang (0) or MSF (1) catalog track,
  then that track's frames, separated by NUL.
- `mp4_repair`: a selector byte whose low bit finishes with chapters, then the file.
- `mux_export`: a selector byte whose low two bits pick the fMP4, Matroska, FLV, or multitrack
  FLV exporter and whose third bit holds superseded groups as a recording does, a big-endian
  `u16` catalog length, the hang catalog JSON, then frames: a track index (modulo the
  catalog's renditions, video first), a flags byte (bit 0 opens a group, bit 1 first moves
  the clock to the next armed deadline, bit 2 finishes the track), a big-endian `u32`
  timestamp in microseconds, a big-endian `u16` length, and the frame in the track's
  container framing. The exporter is polled after every frame, as a live viewer reads.

## What the targets assert

Beyond "does not panic", `fuzz::run` counts the heap a target allocates on its thread
and fails an input whose total bytes or allocations exceed a fixed base plus a constant
per input byte. Every allocation counts, not just what stays live, so the bound catches
work that grows faster than the input, such as rebuffering or reparsing on each write,
as well as memory that does. The constants and what sets them are documented in
`src/fuzz.rs`.

`mp4_repair` also checks that a file it finishes repairs as already finished, and that
every box of it decodes, ending with the `moov` the repair appended.

`mux_export` checks that the fMP4 output is whole boxes that each decode, and the FLV output
a header then whole tags each trailed by its own size, whatever the catalog, codec
configs, timestamps, and frames. Once every track and the broadcast end, the export must
end too, after the clock runs through whatever deadlines it armed.

## When something fails

libFuzzer writes the input to `fuzz/artifacts/<target>/crash-<hash>` and prints the `cargo fuzz`
command to reproduce it. Fix the bug, then commit the input:

```bash
cp fuzz/artifacts/fmp4/crash-<hash> rs/moq-mux/fuzz/regressions/fmp4/
```

`fuzz::tests::regressions` replays everything under `regressions/<target>/` as part of
the normal test suite, so the case stays covered.
