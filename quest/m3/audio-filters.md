# [M] moq-audio filter chain

## Goal

Each audio source can run an ordered built-in processing chain in moq-audio before the
program bus: noise suppression, noise gate, compressor, and limiter, plus
ducking, which lowers one source (music) when another (the microphone) is
active. The
[studio's audio filters](https://github.com/moq-dev/studio/blob/main/quest/m0/audio-filters.md) in moq-dev/studio
configure it per source.

Non-goals: third-party VST3 and CLAP plugin hosting (split into
[out-of-process VST3 and CLAP hosting](/quest/0.24.0/audio-plugin-host.md)).

## Plan

Changed 2026-11-02 (maintainer): the studio moved to moq-dev/studio. The
chain lands here with its own tests and benchmark; the studio's panel and
scene-file shape follow a pin bump there.

Decided 2026-11-09 (maintainer, moq-dev/studio /quest-audit): this moved from
m5 to m3. The studio's m0 audio filters wait on it through the
[filter chain pin quest](https://github.com/moq-dev/studio/blob/main/quest/m0/pin-audio-filters.md),
and m3 is where work a named consumer waits on belongs.

Decided 2026-11-02 (maintainer): the chain runs on the capture producer
before `capture::Producer` fans out to its consumers, so
the bus and a source's own track both carry filtered audio; gain and mute
stay after the split, in the bus `Strip`, so the chain has no gain stage of
its own; a compressor's makeup gain covers level fixes.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ scope this quest
to built-in DSP (noise suppression, gate, compressor, limiter) and cross-source
sidechain ducking, and split out-of-process VST3/CLAP plugin hosting into
[audio-plugin-host](/quest/0.24.0/audio-plugin-host.md) (rejected: keeping plugin
hosting bundled in one `[L]` quest; dropping plugin hosting from `moq-audio`).

Prefer maintained crates over hand-rolled DSP (note `rs/moq-audio/Cargo.toml` already
links `sonora` WebRTC APM, which includes noise suppression; evaluate reusing `sonora`
NS before adding `nnnoiseless`). Benchmark the chain per source so its cost per added
source shows up as a slope.

## Related

- [Out-of-process VST3 and CLAP audio plugin hosting](/quest/0.24.0/audio-plugin-host.md) - third-party plugin hosting split out of this quest
