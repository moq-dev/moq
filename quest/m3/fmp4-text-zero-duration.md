# [S] fMP4 text import accepts ffmpeg's live TTML

## Goal

`moq import fmp4` publishes the cues of ffmpeg's fragmented TTML output
(`-c:s ttml -f mp4 -movflags cmaf+separate_moof+delay_moov+skip_trailer -frag_duration 1000`)
with the timing the source documents give, instead of ending the import.
A text sample whose duration truly cannot be recovered fails with an error
that says so, not one about multi-sample fragments.

## Plan

Found 2026-11-18 while answering
[moq-dev/moq#7945](https://github.com/moq-dev/moq/issues/7945#issuecomment-6975233746).
ffmpeg 9.0.2 is the tool most publishers reach for, and it cannot write
WebVTT into MP4, so TTML is its only subtitle path into `import fmp4`.

Reproduce: encode `testsrc2`, a `sine`, and any `.vtt` file with
`-c:s ttml` and the flags above, then pipe or redirect into
`moq import fmp4`. It ends with `cmaf: multi-sample fragment has a non-final
sample with no duration; DTS is unrecoverable`.

What the file holds (MP4Box `-diso`): every text fragment is a single-sample
`traf` whose `tfhd` sets `default_sample_duration`, most often to 0.
`Defaults::resolve` (`rs/moq-mux/src/container/fmp4/sample.rs`) reads 0 as
unknown, which is right for media, and the text path
(`rs/moq-mux/src/container/fmp4/text.rs`, `sample.duration.ok_or(...)`)
refuses any text sample without one, even a final sample, reusing the
multi-sample error. ffprobe also shows ffmpeg repeating a document at the
same presentation time across fragments (several 607-byte samples at
0.733 s); find out what those repeats mean before implementing, and bring
it back to the maintainer if they undercut the fix below.

Decided 2026-11-18 (maintainer):

- ✅ Fix it, in m3 (rejected: won't fix and document GPAC as the supported
  subtitle muxer, which leaves ffmpeg users with a hard error).
- ✅ End a zero-duration text sample at the next fragment's `tfdt` on that
  track, as media already recovers a final sample's duration, holding one
  text sample back, and give the unrecoverable case its own error.

Implemented in [moq-dev/moq#10574](https://github.com/moq-dev/moq/pull/10574):
a final text sample with no duration is held until its track's next `tfdt`
ends it, one that ends where it starts is dropped, and one never ended
(EOF, discontinuity) or over 128 KiB fails with its own error.

Found 2026-12-04 (ffmpeg 9.0.2 and 9.1, `testsrc2` + `sine` + a 3-cue VTT):
the zero-duration repeats are empty `<div></div>` documents ffmpeg flushes
for each interleaved fragment that passes no subtitle time; they now resolve
to a zero span and are dropped. But at every cue start ffmpeg also writes
empty documents (`<tt/>`, with durations) running past the cue start, then
rewinds the `tfdt` to the cue start for the cue's document (0.500 s +
66.7 ms, then 0.500 s again; 3.000 s to 3.133 s, then 3.000 s), so the
import still ends with `subtitle fragment overlaps the previous one`. Only
content-free documents overlap; documents carrying cues never do. Making
ffmpeg's output import needs a rule for that overlap (see Waiting).

Check cues come out on the catalog clock with their source spans by fetching
the text track during a live publish (`moq fetch --json --group <µs> <track>`).

Caused by: [moq-dev/moq#5281](https://github.com/moq-dev/moq/pull/5281)
added the fMP4 text path with `sample.duration.ok_or(MissingSampleDuration)`,
refusing a final text sample with no duration; TTML import
([moq-dev/moq#5855](https://github.com/moq-dev/moq/pull/5855)) inherited it.

Public API: none. Wire: none.

## Waiting

- Maintainer: ffmpeg's empty TTML documents overlap the cue document after them, rewinding the track's decode time. How should the importer treat them?
  - Drop cue-free text samples in this PR (Recommended) - a TTML document with no content or a WebVTT sample of only `vtte` publishes nothing, and the overlap check compares only samples that carry cues, moving it from fragment planning to publish time; ffmpeg's output then imports end to end
  - Land the zero-duration fix alone - merge #10574 as is and keep this quest for the overlap, so ffmpeg TTML still fails until a later PR
  - Refuse ffmpeg's overlap - its `tfdt` rewinds break ISO BMFF; document GPAC as the subtitle muxer and keep only the zero-duration fix

## Related

- [Audio renditions carry a language](/quest/m3/audio-lang.md) - its CLI demo uses GPAC's WebVTT until this lands
