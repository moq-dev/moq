# [S] Diagnose wrong stdin container formats in moq import

## Goal

When stdin `moq import <format>` receives bytes from the wrong container format, fail promptly on both live and finite streams before declaring a track, naming the likely format and matching `import <format>` subcommand.

Non-goals: changing `moq fetch` default waiting behavior (rejected during `phase = "additive"`), opening a second session to scrape broadcast suggestions, adding `Lease::within`, or changing `moq --listen` grants (handled in [cli-listen-grant](/quest/0.22.0/oss-scan/cli-listen-grant.md)).

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13104](https://github.com/moq-dev/moq/pull/13104)): ✅ narrow this quest to the stdin container format sniffer only; drop the breaking `moq fetch` default change, unplanned `Lease::within`, and 2nd-session suggestion scraper, and fold listener grant enforcement into [cli-listen-grant](/quest/0.22.0/oss-scan/cli-listen-grant.md).

- Today `import ts` (`rs/moq-mux/src/container/ts/import.rs` `Framer::next`) discards non-TS bytes indefinitely on a live stream and on a finite stream exits at EOF with `"input ended before it declared a track"` (`rs/moq-cli/src/publish.rs`).
- Add an opening-bytes format sniffer in `rs/moq-cli/src/publish.rs` that runs only until the importer reaches sync / declares its first track (then disarms with zero steady-state overhead):
  - For `import ts` (`PublishDecoder::Ts`, `TsPrograms`, `TsPassthrough`), fail promptly once a bounded opening window (for example 64 KiB) passes without reaching confirmed 188-byte `0x47` TS sync, instead of hanging on a live non-TS stream.
  - Sniff well-known magic bytes on that opening buffer (`ftyp`/`styp`/`moov`/`moof` at offset 4 -> MP4/fMP4, suggesting `import fmp4` or `import mp4`; `FLV\x01` -> suggesting `import flv`; `0x47` at stride 188 -> suggesting `import ts`; Annex-B `00 00 00 01` / `00 00 01` -> suggesting `import h264`; EBML `1A 45 DF A3` -> Matroska/WebM, noting stdin import does not support it).
  - Attach the format hint both to the early TS no-sync failure and to any pre-track decode or EOF failure across stdin `import` formats (`ts`, `fmp4`, `mp4`, `flv`, `h264`).
- Tests: live (unclosed pipe) and finite fMP4 piped into `import ts` fail promptly naming `import fmp4`; TS piped into `import fmp4` and FLV piped into `import ts` fail naming the right subcommand; valid TS with leading garbage under the opening window still syncs and imports.

Public API: none. Wire: none.

## Related

- [#12949](https://github.com/moq-dev/moq/issues/12949) - original CLI diagnostics issue
- [Apply a grant in moq --listen through the relay's code](/quest/0.22.0/oss-scan/cli-listen-grant.md) - owns the listener grant fix
