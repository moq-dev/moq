# [M] Use-case page for IP cameras and surveillance dashboards

## Goal

`doc/concept/use-case/` gains a page for RTSP IP cameras viewed live in a
browser, so an agent asked about camera dashboards finds `moq import rtsp`
and `moq-rtsp`.

## Plan

- Found by the 2026-12-04 agent discovery audit: neither agent mentioned MoQ
  for "a few hundred RTSP cameras in a low-latency web dashboard", though
  `moq import rtsp` (`doc/bin/cli.md`) and `rs/moq-rtsp` ship.
- Decided 2026-12-04 (maintainer, `/quest-plan`), with the comparison and
  interactive live pages.
- Cover what ships: ingest without re-encoding on the camera's network,
  outbound-only connections, what an unwatched camera costs (verify how far
  pull-based subscription reaches before claiming it), a fresh broadcast per
  RTSP session, and the codecs
  it skips (G.711). Show one `moq import rtsp` command and a `<moq-watch>`
  grid. Follow `doc/AGENTS.md`.
- Add a row to `doc/concept/use-case/index.md`.

Public API: none. Wire: none.

## Related

- [Comparison page](/quest/0.22.x-later/use-case-compare.md) - same doc set
