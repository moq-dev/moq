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

## Required

- [Claim advance race](/quest/m2/claim-advance-race.md) - [moq-dev/moq#10495](https://github.com/moq-dev/moq/pull/10495) gives each job its own identity, which causes this

## Closes

- [#10521](https://github.com/moq-dev/moq/issues/10521)
