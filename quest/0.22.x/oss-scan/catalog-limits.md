# [M] Keep per-rendition work linear in a catalog at its limits

## Goal

Exporting a catalog of 256 renditions in 1 MiB of JSON repeats no work across renditions, or per byte of their names, on each frame, segment, or request. Output is unchanged.

## Plan

From the 2026-12-15 security scan (ANT-2026-7UONSCMB, P81L80KJ, AY5U0FEC, UJ7HVRLL, 63EMHWRT, XQBOXOEK). Readers and publishers already refuse a catalog over either limit, which bounds this work but leaves it slow. Decided 2026-12-23 (maintainer): ✅ land the limits first and these rewrites separately (rejected: one PR).

- HLS (`rs/moq-hls/src/export`): master `NAME` labels, rendition events, and masters waiting on `include`s.
- The CLI's HLS recorder (`rs/moq-cli/src/hls/record.rs`) renders its master playlist only when a rendition it lists changes.
- MKV and MPEG-TS export (`rs/moq-mux/src/container`) key tracks by a number rather than by name.

Prove each with a 256-rendition benchmark case, and the rewritten labels and events against the old definition. Public API and wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-7UONSCMB.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-P81L80KJ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-AY5U0FEC.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-UJ7HVRLL.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-63EMHWRT.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-XQBOXOEK.
```
