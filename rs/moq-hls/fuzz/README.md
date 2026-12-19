# Fuzzing moq-hls

Coverage-guided fuzzing of the HLS importer on a source outside the relay: the master and
media playlists, their byte ranges and init maps, and the fMP4 segments they list, over two
passes of a live import.

```bash
cargo install --locked cargo-fuzz
just rs fuzz playlist
```

Extra arguments pass through to libFuzzer, so `just rs fuzz playlist -- -max_total_time=300`
bounds a run. The Weekly workflow runs it for five minutes, resumes from the previous run's
minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/moq-hls/`; it is in `moq-hls`'s
`fuzz` module (`src/fuzz.rs`, and `src/import/fuzz.rs` for the importer's private step), so
`just check` replays it on the pinned stable toolchain. `moq_hls::fuzz::playlist` runs under `moq_mux::fuzz::run`, which bounds the heap an input allocates; the shim
and the crate's test binary both register moq-mux's counting allocator, so `just check`
enforces the bound on every seed and regression too. Each input writes its files into a fresh scratch directory of its own and
imports it through a `file://` URL. Its fetches may open only the files it wrote, so a
playlist naming any other path reads none of the host's, and an input replays the same
anywhere. `just rs fuzz` regenerates `fuzz/seeds/playlist/` from
`moq_hls::fuzz::seeds()` before each run: live playlists over moq-mux's fMP4 fixture that
grow and end, by byte range, by file, and with a separate audio rendition. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

moq-mux's `fmp4` target covers the segment parser alone; this one covers the playlists
(m3u8-rs) and what the importer does with them.

## What the target asserts

The framing is documented on `moq_hls::fuzz::playlist`. Beyond "does not panic":

- Every rendition the catalog lists is a track the broadcast publishes, after each pass.
- An import whose playlists all ended finishes.
- The heap stays within `moq_mux::fuzz::run`'s bound.

## When something fails

Fix the bug, then commit the input under `regressions/playlist/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
