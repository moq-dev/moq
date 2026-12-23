# [M] Limit a catalog to 1 MiB and 256 renditions

## Goal

Every hang and MSF catalog reader, in Rust and JS, refuses a catalog over 1 MiB of JSON or 256 renditions, and our publishers refuse to create one.

## Plan

From the 2026-12-15 security scan (ANT-2026-UHOM8TVZ, 3YJNLE45). It also bounds the per-rendition work behind 7UONSCMB, P81L80KJ, AY5U0FEC, UJ7HVRLL, 63EMHWRT, XQBOXOEK, and TWXD4EWA, which get no quest of their own.

Decided 2026-12-22 (maintainer): ✅ 1 MiB, matching the CLI's report limit (rejected: 8 MiB; a setting per reader), and ✅ 256 renditions, above the roughly 200 streams one legal MPEG-TS PMT section can list (rejected: 1,024; the size limit alone).

- `rs/hang/src/catalog/consumer.rs` and the MSF consumer set `max_size`. Fix the `max_size` doc, which claims a group limit that doesn't exist.
- Read one snapshot per group and refuse further frames, as the hang draft requires.
- Count renditions across video, audio, text, and thumbnails after `include`s are left out, since each include is its own catalog.
- The producer refuses the rendition that would pass either limit, so WHIP offers, PMTs, and fMP4 imports fail there. fMP4 import accepts up to 2 MiB of codec config, which can no longer publish.
- `rs/moq-json/src/strict.rs`: drop the duplicate-key scratch when its capacity exceeds the document just read.
- Put both numbers in `drafts/draft-lcurley-moq-hang.md` under Security Considerations.

Prove the claim for the seven findings above with a 256-rendition case each, and give any that is still slow its own fix here. Public API: additive errors. Wire: none; the draft gains consumer limits.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-UHOM8TVZ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-3YJNLE45.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-7UONSCMB.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-P81L80KJ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-AY5U0FEC.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-UJ7HVRLL.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-63EMHWRT.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-XQBOXOEK.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-TWXD4EWA.
```
