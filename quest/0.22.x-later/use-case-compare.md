# [M] Docs page comparing MoQ with WebRTC and LL-HLS

## Goal

`doc/concept/use-case/` gains a factual comparison of MoQ with WebRTC and
LL-HLS, so an agent weighing them finds latency, scaling, browser coverage,
and gaps stated by the project instead of third-party blogs.

## Plan

- Found by the 2026-12-04 agent discovery audit: across 20 answers, the
  decisive factors were browser coverage, production maturity, latency
  evidence, and DRM. One agent wrongly said older iOS cannot play, missing
  that Safari plays over the WebSocket fallback, which only
  `doc/concept/transport.md` and the JS library's browser table
  (`doc/lib/js/index.md`) explain.
- Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ add this page, interactive
  live, and IP cameras (rejected for now: native apps and games). Agents draft
  this technical docs prose; it is not marketing copy.
- Follow `doc/AGENTS.md`: describe only what ships, state conditions with
  each claim, and link references rather than repeating them.
- Cover per protocol: latency range and what sets it, fan-out model and cost,
  browser and device coverage (Safari on the WebSocket fallback and why),
  ingest options, and gaps stated plainly (DRM, smart TVs and consoles,
  standard status). Back every MoQ number with a measurement in this repo,
  such as a `moq-bench` result or a reproducible command, or leave the number
  out.
- Add a row to `doc/concept/use-case/index.md`, or link the page from its
  intro if a row does not fit the table.

Public API: none. Wire: none.

## Related

- [moq-dev/moq.dev#330](https://github.com/moq-dev/moq.dev/issues/330) - the site can link this page
- [Agent discovery audit](/quest/0.22.x-later/agent-discovery-audit.md) - measures whether it helps
