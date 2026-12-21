# [XS] Delete the proxied streams epic

## Goal

This epic and its children (`stream.md`, `moqt.md`, `grants.md`) are
deleted, unbuilt, once no downstream plan reads the epic's absence as PROXY
having shipped. It proposed `PROXY <broadcast>`, one bidirectional stream of
opaque bytes routed hop by hop, carried as `.proxy/` tracks through hops
without it, behind new `dial` and `listen` grants. No code, API, or wire
changes.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10157](https://github.com/moq-dev/moq/issues/10157), replacing
[moq-dev/moq#9816](https://github.com/moq-dev/moq/pull/9816)): ✅ delete the
epic (rejected: keeping PROXY parked in m3, clutter for a direction the
maintainer rejected). It helps only ordered byte streams, at the cost of a
new wire stream type, conversion machinery, and a new grant surface, and
`AGENTS.md` asks before building TCP tunnels a large live-media platform
would not use. Client/server flows stay on plain two-track sockets
(`.server` / `.client`), documented in the standalone draft
`draft-lcurley-moq-socket`
([moq-dev/moq#9817](https://github.com/moq-dev/moq/pull/9817)). Bounding a
1:1 socket's per-hop cache is
[unbounded groups](/quest/0.22.x/unbounded-groups/README.md)' job.
✅ Landing order (maintainer, 2026-11-28): downstream planning references
that read this epic's absence as "PROXY shipped" go first (rejected: delete
first and update them after). Its three children were deleted in this
import, since a wait on this README does not hold them; the README stays
until the wait below clears.

This README's remaining work: once the wait clears, `quest rm
quest/m3/proxy/README.md` in a deletion-only PR. The rejected design's decisions are in
git history.

Decided 2026-12-06 (maintainer, `/quest-plan` in [moq-dev/moq#10845](https://github.com/moq-dev/moq/pull/10845)):
✅ deleting `PROXY` inside MoQ stands, but the `draft-lcurley-moq-socket` rationale above
is superseded: hop-by-hop unicast `stream` and `datagram` forwarding now lives in
`rs/kixel-net` ([unicast-stream](/quest/0.22.x/kixel-net/unicast-stream.md) and [unicast-datagram](/quest/0.23/kixel-net/unicast-datagram.md), `kixel-00-wip`, outside MoQ)
behind explicit `dial`/`accept` grants, and `draft-lcurley-moq-socket` is dropped from
IETF submission.

## Waiting

- kixel-ai/kixel.ai: `quest/m1/proxy.md` no longer checks that
  `quest/m3/proxy/` 404s on moq main (its `## Waiting` item reading the
  epic's deletion as PROXY having shipped). Check that file on kixel.ai's
  `main`.

## Closes

- [#10157](https://github.com/moq-dev/moq/issues/10157)
