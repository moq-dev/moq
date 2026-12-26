# [S] Replace ContainerSink and flat SubscribeArgs bag with a typed ExportMode enum in moq-cli

## Goal

Delete the redundant `ContainerSink` flattening struct between `ExportSink` and `SubscribeArgs` in `moq-cli`, replace `SubscribeArgs`'s flat bag of format-specific options with a typed `ExportMode` enum that enforces format invariants statically (including `mp4`'s required `--output` path and TS semantic-vs-passthrough options), and unify the duplicated stdout chunk write loops in `rs/moq-cli/src/subscribe.rs`.

Non-goals: changing any CLI flag, subcommand, output format, or exit behavior (`moq-cli` is a binary crate with no `lib.rs`); removing relay flags from `moq` (covered by `/quest/0.23/cli-relay-flag-cleanup.md`).

## Plan

Today `ExportSink` (`rs/moq-cli/src/args.rs:1315-1380`) is already a typed per-format enum, yet `ExportSink::container()` flattens it into an 11-field `ContainerSink` option bag (`args.rs:1384-1405`), `ContainerSink::subscribe()` copies every field verbatim into a 13-field `SubscribeArgs` bag (`args.rs:1407-1430`, `rs/moq-cli/src/subscribe.rs:203-246`), and `subscribe.rs` then re-matches `SubscribeFormat` while ignoring ~9 irrelevant fields per format and validating `mp4`'s `--output` at runtime (`self.args.output.clone().context("an mp4 export records to --output")?` at `subscribe.rs:729`). Meanwhile `write_fmp4`, `write_mkv`, `write_h264`, and `write_h265` (`subscribe.rs:703-805`) repeat the same chunk-read / `write_all` / `flush` stdout pump.

1. **Delete `ContainerSink` and `SubscribeFormat` flattening** (`rs/moq-cli/src/args.rs:1315-1430`, `rs/moq-cli/src/main.rs:1423`):
   - Replace `ExportSink::container(&self) -> Option<ContainerSink>` + `ContainerSink::subscribe(...)` with a single `ExportSink::subscribe(&self, catalog: Option<CatalogFormatArg>, select: SelectArgs) -> Option<SubscribeArgs>` that constructs the typed `ExportMode` directly from each `ExportSink` arm.
2. **Replace flat format fields in `SubscribeArgs` with `enum ExportMode`** (`rs/moq-cli/src/subscribe.rs:203-260,700-820`):
   - Keep shared fields (`catalog`, `select`) on `SubscribeArgs` alongside `mode: ExportMode`:
     - `ExportMode::Fmp4 { max_delay: Option<Duration>, fragment_duration: Option<Duration> }`
     - `ExportMode::Mp4 { output: PathBuf, max_delay: Option<Duration>, fragment_duration: Option<Duration> }` — makes missing `--output` unrepresentable and removes the runtime `.context("an mp4 export records to --output")?` check (`subscribe.rs:729`).
     - `ExportMode::Mkv { delay: Option<Duration>, fragment_duration: Option<Duration> }`
     - `ExportMode::Flv { delay: Option<Duration> }`
     - `ExportMode::AnnexB { codec: AnnexBCodec, max_delay: Option<Duration> }` (`H264 | H265`)
     - `ExportMode::Ts { delay: Option<Duration>, follow: Duration, stitch: bool, mux_rate: Option<u64>, tracks: Vec<TrackFilter>, mode: TsMode }` where `TsMode` separates semantic muxing from passthrough (`Passthrough { rtp: Option<RtpArgs> }` vs `Semantic`), preventing RTP-without-passthrough or semantic-only flags drifting silently.
   - Check any test/CLI callers constructing `SubscribeArgs` directly and update them to construct `ExportMode` variants.
3. **Unify stdout write loops** (`rs/moq-cli/src/subscribe.rs:703-805`):
   - Extract one small async chunk-pumping helper (writing and flushing each chunk to an `impl AsyncWrite + Unpin`) shared across `fmp4`, `mkv`, `flv`, and `AnnexB` (`h264`/`h265`), removing the repeated per-format write/flush boilerplate while keeping `mp4` (file recording + cancel-finish) and `ts` (follow/stitch/RTP) specialized.

Verify:

- All `moq-cli` CLI parsing and export tests (`fmp4`, `mp4`, `mkv`, `flv`, `h264`, `h265`, `ts` semantic + passthrough + RTP) pass unchanged.
- Run `just check`.

Public API: none (binary crate). Wire: none.

## Related

- [Clean up relay flags on moq CLI](/quest/0.23/cli-relay-flag-cleanup.md) - `0.23` user-facing CLI flag cleanup
