# [M] Bound the fMP4 fragments we build

## Goal

fMP4 and HLS export never hold more samples in one fragment than the importer accepts in one, and copy no sample payloads.

## Plan

From the 2026-12-15 security scan (ANT-2026-OYA8HKNJ, REPTGPCV, IF6XV929), in `rs/moq-mux/src/container/fmp4`:

- Close a part (`parts.rs`) and flush a file fragment (`export.rs`) at `MAX_FRAGMENT_SAMPLES`, or at the byte share the init path uses. A continuation fragment is legal inside a group.
- Slice samples out of the received `Bytes` instead of copying each one (`mod.rs`).
- Track a run's minimum and maximum PTS as frames arrive, instead of folding the run per frame.

[#13095](https://github.com/moq-dev/moq/pull/13095) edits these files. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-OYA8HKNJ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-REPTGPCV.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-IF6XV929.
```
