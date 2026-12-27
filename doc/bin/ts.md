---
title: MPEG-TS
description: Carry MPEG-TS through MoQ demultiplexed into tracks or as verbatim packets via passthrough
---

# MPEG-TS

`moq import ts` reads MPEG-TS from stdin and `moq export ts` writes MPEG-TS to stdout. [SRT](/bin/srt) supports the same two modes over the network.

```bash
# Semantic (default): demux into MoQ tracks, rebuild a clean TS on export
moq --connect https://relay.example.com/anon --broadcast event.hang import ts < feed.ts
moq --connect https://relay.example.com/anon --broadcast event.hang export ts > out.ts

# Passthrough: carry raw 188-byte packets verbatim
moq ... --broadcast event.hang import ts --passthrough < feed.ts
moq ... --broadcast event.hang export ts --passthrough > out.ts
```

For an existing MPEG-TS feed, pipe it directly (for example via `tsp`) rather than remuxing through `ffmpeg -f mpegts`, which strips extra PIDs like SCTE-35 and DVB SI.

## Choose a mode

| | Semantic (default) | Passthrough (`--passthrough`) |
| --- | --- | --- |
| **Wire layout** | One track per elementary stream + preserved PSI/SI. | Single track of raw 188-byte packets. |
| **Browser & `moq play`** | Playable (H.264/H.265 + AAC/Opus; AC-3/E-AC-3 in `moq play`). | Not playable by media players. |
| **Congestion & loss** | Per-track priority; video resumes cleanly at next keyframe. | Whole runs dropped; gaps stay gaps. |
| **Scrambled / MPTS** | One clear program per broadcast (`--program`). | Carries scrambled services and full MPTS unchanged. |

Use **semantic** mode unless you need the source's exact packets, scrambled services, or an untouched MPTS.

## Semantic mode

Supported codecs and payloads (no transcoding):

- **Media tracks**: H.264, H.265 video; AAC (ADTS), MP2, AC-3, E-AC-3, Opus audio. E-AC-3 keeps only independent substream 0, so 7.1 and wider imports as 5.1.
- **Carried whole**: MPEG-2 video, LATM AAC, KLV metadata, subtitles/teletext, SCTE-35, DSM-CC, private sections, and DVB SI tables on PIDs `0x0010`, `0x0011`, `0x0012`, and `0x0014`.
- **Damaged input**: packets with transport errors or continuity loss drop only the affected unit on that PID while other tracks continue; feed health is reported in [MPEG-TS stats](/concept/stats#mpeg-ts-sections).

### Programs and changes

Semantic mode publishes one program per broadcast. For an MPTS, pick a program with `--program <num>` or publish every program to its own broadcast (`event/<num>.hang`) with `--program all`. A PAT listing more than 253 programs, as many as one PAT section holds, ends the import with an error.

PMT stream additions/removals and PAT updates are followed automatically. If the source PCR jumps onto a new timeline (rewind or unflagged jump >10s), `import ts` republishes under a fresh [identity](/concept/moq-lite#publisher-identities); pass `--stitch --follow 10s` on `export ts` to transition cleanly as a marked program switch. `--program all` ends at such a jump instead.

### Export

- Select specific streams with repeatable `--track` (`video`, `audio`, `teletext`, `scte35`, `pid=...`, `lang=...`, `name=...`).
- Live exports join at the live edge and pace output with a `--delay` of `1s` past the largest catalog `delay + jitter` by default (`1s` for passthrough). A live export fails if a track's frames all miss an explicit delay.
- Both modes play finished recordings from the first frame at real-time pace and pause for stalls. `--delay 0s` emits immediately from the start of a recording or the live edge of a broadcast.
- Constant-bitrate sources are padded by default to their measured mux rate plus about 60 kb/s of framing (more for AAC when `--delay` is under 50 ms), up to the default DVB-ASI ceiling of about 213.7 Mb/s, so leave headroom on a fixed-rate link or set `--mux-rate <bps>`. An export that joins in the source's first two seconds, or that `--stitch` moves onto a restarted `import ts`, starts unpadded and pads once `import ts` has measured the rate, and stays unpadded, with a warning, while `--delay` is too short to send the audio as far ahead as it needs or for the video's HRD buffers; `--mux-rate <bps>` pads from the first byte and across restarts. Exports with `--track`, variable-rate sources (`muxRate: 0` in the catalog), and `--mux-rate 0` are unpadded.
- Send the 7-packet runs through UDP tools such as `tsp --realtime --max-input-packets 7 -I file - -O ip HOST:PORT`.

## Passthrough mode

`import ts --passthrough` carries 188-byte packets verbatim from its first group on: it drops whatever precedes the PAT, PMT, PCR, and a group start, and a live export drops runs that miss their `--delay` rather than bursting them. It groups on video `random_access_indicator` or every second, and paces export on the source PCR (`--pcr-pid` picks a clock PID other than the first program's; the PAT and PMT are still required). With `--stitch`, packets added ahead of a replacement publisher's declare the seam, so receivers reset there instead of reporting a clock jump and packet loss. A PID that returns later than `--delay` has buffered, such as a rarely repeated table, is not marked and shows a continuity error.
For SMPTE ST 2022-7 redundant output from a constant-rate source, add `--rtp udp://HOST:PORT --rtp-rate <bps>`. Two independent legs emit identical 7-packet RTP datagrams, sequence numbers, and 90 kHz timestamps when they share the same `--rtp-rate` and SSRC and their wall clocks agree within a minute. The SSRC defaults to a hash of the broadcast's full path, so set `--ssrc` on both when the legs reach it by different paths. See [Redundant ingest](/setup/redundancy).

For wire details, see [draft-lcurley-moq-mpegts](/draft/moq-mpegts) and `moq import ts --help` / `moq export ts --help`.
