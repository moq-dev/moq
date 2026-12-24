# [M] Restore shared text export core and CLI sidecars

## Goal

Restore the shared WebVTT and SubRip cue decoder, reader, cue conversion,
format writers, and `moq export vtt` / `moq export subrip` sidecars as the
first independently reviewable child of the text-export epic.

## Plan

Restore `moq_mux::container::text::Decoder` and its reader, cue conversion,
format writers, and the CLI sidecars. Include the shared tests from
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) for `vtt`,
`ttml`, `utf8`, and `transcript`, final-segments-only transcript output, and
CLI behavior. `moq export srt` remains the SRT transport, so this sidecar keeps
the full `subrip` name.

Before this child merges, add focused regressions for empty cue spans that
would overlap another cue and held `utf8` cues that cross a `Cut`. A held cue
must end only at a known strictly later media boundary and must be dropped
when no such boundary exists. The decoder must never bridge a dropped group or
invent a media-time end. Keep the CLI, decoder, reader, transcript, and
documentation tests with this implementation.

The 2026-12-15 security scan found these in the removed code, so the restored
version must hold them:

- A cue time that doesn't fit `Timestamp` is an error, never zero
  (ANT-2026-CU2FHYAI).
- Held cues live in an ordered map, bounded by the bytes they hold
  (ANT-2026-NB97ML28).

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-CU2FHYAI.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-NB97ML28.
```

## Role

- advice
