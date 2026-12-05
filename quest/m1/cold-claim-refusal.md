# [M] First-party request holders survive a cold claim's first job

## Goal

A first-party reader that resolves a cold on-demand path through a relay
reads the job's broadcast instead of failing when the job announces and the
claim's broadcast ends `Unroutable`. This covers every holder
[moq-dev/moq#10521](https://github.com/moq-dev/moq/issues/10521) lists:
moq-hls's cold first `GET master.m3u8` (`Server::resolve`), `moq_mux::Source`
sibling pins and `moq play`, `moq export`, WebRTC egress (WHEP), `moq fetch`,
outbound WHIP, and RTMP. A cold-handoff test covers them, unlike
`rs/moq-cli/tests/integration/identities.rs`, which pre-wakes its path.

## Plan

Decided 2026-12-05 (maintainer): ✅ pull this quest forward from m3 to m1
and start it now, since a downstream pin bump waits on it (rejected: leaving
it in m3 until after the `0.22.0` cut). This overrides the
[questline](/quest/README.md)'s 2026-11-28 rule that m1 holds only quests
claimed before that date, for this quest only.

Decided 2026-12-03 (maintainer, [moq-dev/moq#10382](https://github.com/moq-dev/moq/pull/10382)):
✅ ship 0.22 with this limitation and a known-limitation line in the release
notes (rejected: fix it before the cut).

1. Make each holder keep following the path through initial acquisition,
   past a superseded claim, until its first usable track opens, then pin that
   identity. Everything after keeps the never-splice-two-identities rule. This
   needs no API or wire change.
2. Then judge a lite-07 RESOLVE stream as an additive SETUP extension, so a
   bare remote `request(path)` succeeds the first time. Asking the maintainer
   before building it, since it is a wire change.

Findings so far:

- Reproduced at the moq-mux layer: a worker claiming `job`, linked to a viewer
  over one lite-07 memory session, answers each request with a job of its own
  identity. `Source::subscribe_track` on a sibling `../job/cam` fails
  `Unroutable` on `main`.
- When that first track fails, the viewer's origin already ranks the job's
  exact route first: a fresh `request(path, None)` resolves the job's
  identity and reads its first group, and the worker starts no second job.
  So a holder can hand off without waiting on a timer: on its first track
  failing before any track of the pin opened, it requests the path again and
  moves to the result only when that is another identity, otherwise it
  reports the original failure.
- `moq_mux::Source` can make its pins provisional until a track opens through
  it (the catalog, `subscribe_track`, the container exports, JSON entries),
  with no API change. Several listed holders open tracks themselves on a
  broadcast `Source` hands out, though: moq-hls renditions
  (`Source::bind`, then `Binding::poll_broadcast`), `moq play` renditions
  (`Source::bind`), WebRTC egress (`Source::resolve`), and moq-ffi
  (`Source::resolve`). `Source` cannot tell whether such a caller opened a
  track, so it cannot move their pin without risking splicing two identities
  into one output, which is why step 1's "no API change" does not hold for
  them.

## Waiting

- Maintainer: the holders that open tracks on a broadcast `moq_mux::Source` hands out (moq-hls renditions, `moq play` renditions, WebRTC egress, moq-ffi) need a way to report a track opening or failing before `Source` may move their provisional pin onto a cold claim's job. Which path should this quest take?
  - Additive `Binding::poll_track` (Recommended) - add one method to `moq_mux::Binding` (and its async `track()` wrapper) that resolves the bound broadcast and a track of it once the track's info answers, following a superseded cold claim onto its job and fixing the pin; move the external holders onto it. Covers every listed holder with one additive API, which makes this an m2 change under the post-cut milestone model.
  - Internal only - provisional pins with the hand-off at moq-mux's own openers and the CLI and moq-hls catalog acquisition, no public API. moq-hls renditions, `moq play` renditions, WebRTC egress, and moq-ffi keep failing on a cold sibling, documented as needing a warm path.
  - lite-07 RESOLVE stream - skip to step 2, an additive SETUP extension that tells a remote reader which identity answers before it resolves, fixing bare `request(path)` everywhere. A wire change, so m3, and it slows a claim's held answer from 1 to 2 RTT.

## Related

- Claim advance race (done in [moq-dev/moq#10495](https://github.com/moq-dev/moq/pull/10495)) - gives each job its own identity, which causes this

## Closes

- [#10521](https://github.com/moq-dev/moq/issues/10521)
