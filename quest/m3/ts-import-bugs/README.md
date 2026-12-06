# Fix semantic TS import corruption, unbounded SI, and broadcast resilience

## Goal

`moq import ts` fixes every non-breaking silent-corruption, unbounded-memory, and clock/sync bug found in the MPEG-TS audit and handles routine broadcast stream events (AAC PCE layout changes, DVB AC-3/E-AC-3, E-AC-3 dependent substreams, MP3 on `0x03`/`0x04`, and truncated PES headers) without crashing healthy streams, while keeping strict fail-loud on genuinely malformed headers.

Non-goals: adding 1080i 2-field PES timing without descriptor `0x2A`, ATSC PSIP `0x1FFB`, LATM AAC decoding, or CEA-608/708 extraction. The in-place ES descriptor relaxation lives separately in the wire-phase quest [ts-descriptor-in-place](/quest/m3/ts-descriptor-in-place.md) so these non-breaking fixes can ship as patches.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ fix clear corruption/DoS bugs and add non-breaking broadcast resilience while preserving `#9170`/`#9243`'s fail-loud rule for genuinely malformed headers (rejected: leaving messy broadcast feeds to passthrough only; expanding to full broadcast codecs like LATM AAC / ATSC PSIP / CEA-608/708 now). Split into focused per-area children so each PR stays small and independent.
