# [M] Use-case page for interactive live: auctions, betting, live shopping

## Goal

`doc/concept/use-case/` gains a page for interactive live video, where every
viewer must see the same moment within about a second and react, so an agent
asked about live auctions or betting finds MoQ.

## Plan

- Found by the 2026-12-04 agent discovery audit: neither agent mentioned MoQ
  for a live auction prompt, recommending managed WebRTC.
- Decided 2026-12-04 (maintainer, `/quest-plan`), with the comparison and IP
  camera pages.
- Cover what ships: each viewer's latency target (a local buffer on top
  of that viewer's delivery delay, so it neither bounds end-to-end latency
  nor synchronizes viewers, and the app coordinates shared moments and bid
  deadlines), the viewer choosing its
  buffer, bids and auction state on data tracks over the same
  session (or beside it), relay fan-out, and the WebSocket fallback's effect
  on fairness. Follow `doc/AGENTS.md`, and match the existing pages' shape
  (`doc/concept/use-case/distribution.md`).
- Add a row to `doc/concept/use-case/index.md`.

Public API: none. Wire: none.

## Related

- [Comparison page](/quest/0.22.x-later/use-case-compare.md) - shares the latency and browser facts
