---
title: moq-mux
description: Container import and export
---

# moq-mux

[![crates.io](https://img.shields.io/crates/v/moq-mux)](https://crates.io/crates/moq-mux)
[![docs.rs](https://docs.rs/moq-mux/badge.svg)](https://docs.rs/moq-mux)

Turns existing container formats into [hang](/concept/hang) broadcasts and
back. This is what `moq import` / `export` and the gateways are built on.
Native players also use its `sync` to present a broadcast's tracks on one clock,
anchored on the earliest arrival any track has seen. Tracks stay together in the
steady state, and one that stalls plays late instead of holding the others.
The caller supplies the jitter target, decoders, and output devices; a presenter
can select the newest due picture without waiting and repeat it during a stall.

| Format | Import | Export | Notes |
| --- | --- | --- | --- |
| fMP4 / CMAF | yes | yes | Audio/video unwrapped to `legacy` by default, or published whole as `cmaf` with `with_cmaf`; `wvtt` subtitles import as timed WebVTT text and `stpp` TTML (IMSC timing profile) as `ttml` documents on the broadcast clock, preserving source language and label when present; a fragment's final text sample with no duration (as ffmpeg's TTML writes) ends at the track's next fragment, and one whose next fragment never arrives fails the import; a text sample without cues (an unstyled TTML document whose body holds only empty `div`s, as ffmpeg writes between cues, or a WebVTT sample of only `vtte`/`vtta`) publishes nothing and may overlap the next, while overlapping samples with cues are refused; other subtitle codecs are skipped. Import streams media samples as they arrive; each track's samples must be in forward byte order, and a `moov` or `moof` over 2 MiB, a text sample over 32 MiB (128 KiB without a duration), a `moof` of more than 131,072 samples, or a `moov` of more than 256 tracks is refused. Export, and the regular MP4 recorder built on it, writes `vtt`, `utf8`, and `transcript` text renditions as `wvtt` WebVTT tracks with the rendition's language and label; TTML and other text formats are not written. |
| MP4 | yes | yes | `mp4::Import` publishes a regular MP4, its `moov` before or after its media, or a fragmented one, as one `legacy` frame per audio or video sample, applying each track's edit list when it is leading empty edits and one media edit at rate 1 (any other list, such as a splice or a rate change, plays the media whole from its first media edit's start, as `mp4::Sample` describes); it holds up to 64 MiB of media before a trailing `moov` and refuses more. Samples publish in file order, so a sample stored before one published ahead of it is refused. `mp4::Reader` indexes a seekable file's samples for seeking and pacing. Other tracks, such as subtitles, and tracks whose media lies in another file, are skipped, and no CEA-608 captions are extracted from the video. `mp4::Export` records a broadcast into a file that stays a playable fragmented MP4 while it grows, and `Export::finish` (or `mp4::repair` after a crash) turns it into a regular MP4 with its `moov` at the end without moving the media. |
| MPEG-TS | yes | yes | H.264/H.265; AAC, MP2, AC-3, E-AC-3 (7.1 and wider import as 5.1), Opus up to 7.1; SCTE-35 sections and every other undecoded PES stream (KLV, subtitles) as tracks; service tables round-trip. |
| FLV / RTMP | yes | yes | Legacy H.264 + AAC + MP3, plus enhanced-RTMP HEVC, AV1, VP9, Opus, AC-3, E-AC-3, and multitrack. |
| Matroska / WebM | yes | yes | Import streams each block into its frame in one pass, retaining no declared size. It refuses subtitle tracks, CMAF output, video `BlockGroup`s with fields after their `Block`, a `CodecPrivate` before its `CodecID`, and decoder configs carrying extra metadata (any FLAC metadata block after STREAMINFO, OpusHead extension fields, av1C OBUs beyond the sequence header and HDR metadata, AAC AudioSpecificConfig bytes past its last field or with a non-AAC object type's config): remux video as `SimpleBlock`s, extract subtitles separately, and remux FLAC so its `CodecPrivate` holds only STREAMINFO. Stripping tags is not enough, since seek tables and padding are refused too. ffmpeg's `-c:a copy` keeps only STREAMINFO, except for channel layouts FLAC does not define (such as 5.1 with back surrounds, ffmpeg's `-ac 6` default, or 4.0): there ffmpeg adds a Vorbis comment holding the channel mask, so those are refused. An hvcC keeps only its parameter sets, dropping SEI such as x265's encoder settings. Export writes text renditions as `S_TEXT/WEBVTT` subtitle tracks (`S_TEXT/UTF8` for `utf8`), one `BlockGroup` per cue, which makes the file `matroska` rather than `webm`. |
| Annex-B (H.264, H.265) | yes | yes | Parameter sets extracted to the catalog or re-injected per keyframe. |
| WebVTT, SubRip | no | yes | `container::vtt` and `container::srt` write one text rendition as a sidecar file. `container::text::Decoder` converts each text-native format to cues once for every exporter: `vtt` keeps each cue's text and settings (dropping `STYLE` and `REGION` blocks), `utf8` cues end at the next, `ttml` becomes a cue per paragraph, and a `transcript` a cue per final segment, with a `<v Speaker n>` voice span when it names a speaker. |

Importers fill the catalog from the bitstream, split groups at keyframes, and
publish the source's own timestamps, mapped to the wall time the first frame
arrived. The catalog clock never moves once something uses it: an importer that
starts after a data track, a capture, another importer, or a pinned clock
shifts its timestamps onto that clock instead, landing its first frame at now.
The media and the hang and MSF catalog groups are all stamped on that one clock. It keeps reading the clock the broadcast was created under,
even when a write comes from another runtime or thread. A `catalog::Timebase`
gives renditions on one timestamp base one shared shift. A stream whose decoder
identity changes, such as an SPS with a new profile or level or an audio header
with a new sample rate, continues under a new track name
(`<name>/<n>` for the codec importers) while the old track ends; everything else,
such as the coded size, updates the rendition in place. A
timeline that rewinds ends the import. The MPEG-TS import ends with an error at
a clock step onto another timeline, or a PAT naming another program;
`ts::Republish` carries on past it, publishing what follows as a new identity of
the broadcast. fMP4 export fixes its track
set at the init segment, so a new rendition or a changed configuration ends the
export. The [MPEG-TS guide](/bin/ts) covers the MPEG-TS specifics: one program
per broadcast, private PES, passthrough, acquisition, and loss.

Exporters take a catalog stream alongside the source. Choose its encoding and
rendition selection before exporting; the same stream shape drives every container.
MPEG-TS metadata is retained when the stream uses `ts::Ext`.

A container read yields frames plus two markers in delivery order: a gap where
media after what was read will never arrive (a skip, a hole), carrying where it
starts and how long it lasts as an upper bound, and an end where the publisher
declared its media stops (a pause, a source switch, the finish). Joining
mid-track is not a gap.

Data tracks are catalog entries too. The [hang page](/concept/hang#data-tracks)
describes the modes. A capture time converts onto the broadcast clock; a
timestamp taken from the source is published as given and lines up with media
only when they share that clock.

```bash
cargo add moq-mux
```

The `poll_*` methods work by default. Enable the `async` Cargo feature to await
the exporters' `next()`, a container's `read()`, and the async constructors such
as `catalog::Consumer::new` and `Source::catalog` instead.

API: [docs.rs/moq-mux](https://docs.rs/moq-mux). The commands that exercise it
are [`moq-cli`](/bin/cli).
