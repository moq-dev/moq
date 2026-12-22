# [M] Keep HLS playlists linear in the catalog

## Goal

A master or media playlist lists each rendition once per group it belongs to, so its length grows linearly with the catalog. An unread response holds one copy of the request's query and shares the catalog snapshot, whatever the playlist's length.

## Plan

From the 2026-12-15 security scan (ANT-2026-39851FZ4, 932NEL39), in `rs/moq-hls/src/export/{master,playlist}.rs`:

- Group audio by codec family and list the union in `CODECS`, and refuse a codec the exporter can't package when the rendition is built. Today each video is written once per distinct audio codec string.
- Render bodies line by line from the shared snapshot and the one query, which still goes on every child URL.
- Number duplicate `NAME`s instead of repeating a character.

Shorter include URLs change a published field, so they wait for [hls-include-hash](/quest/0.23/hls-include-hash.md). The part URLs that [#12733](https://github.com/moq-dev/moq/pull/12733) added to media playlists count too. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-39851FZ4.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-932NEL39.
```
