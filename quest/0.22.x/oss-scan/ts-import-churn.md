# [M] Publish at most one catalog per MPEG-TS decode call

## Goal

One `decode` call publishes the catalog at most once, however many streams it adds, ends, or restarts, and a silent track holds at most one discontinuity marker.

## Plan

From the 2026-12-15 security scan (ANT-2026-KFZWROLF, VQJO1K16, RLGZ90NS), in `rs/moq-mux/src`:

- Let an importer hold the catalog across a `decode` call, so its edits stage and publish on release. `Gate::Buffering` already does this for the first publish. Viewers then never see a half-applied table.
- `Pmt::parse` (`ts/psi.rs`) refuses a section past `SECTION_LENGTH_MAX`, which only the PAT enforces today.
- An ADTS format change needs a second frame in the new format before the track restarts, except at the end of the stream, where a last lone frame is kept as today.
- `Producer::discontinuity` (`container/producer.rs`) does nothing when its newest group is already the marker and no frame has been written or buffered since, replacing the program-wide `Import::published`.

[#12885](https://github.com/moq-dev/moq/pull/12885), [#13093](https://github.com/moq-dev/moq/pull/13093), and [#13097](https://github.com/moq-dev/moq/pull/13097) touch these files. Land it before [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) moves `psi.rs`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-KFZWROLF.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-VQJO1K16.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-RLGZ90NS.
```
