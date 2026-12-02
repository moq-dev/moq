# [S] The multi-token request cost is profiled

## Goal

The remaining multi-token gap in `request_tokens`
(`just bench -- -p moq-net --features fuzz --bench auth`) is profiled,
and its cause either fixed or recorded in this quest's PR with numbers.

## Plan

Decided 2026-10-31 (user, /quest-plan of the follow-ups from the 2026-10-31 /quest-complete run), from [moq-dev/moq#7211](https://github.com/moq-dev/moq/pull/7211),
which finishes request tokens.

Moved to m4 2026-11-12 (maintainer, /quest-audit): only the profiling remains, a benchmark nobody waits on.
The renewal half is gone: merged #7211 applies one rule to a REQUEST_UPDATE's
AUTHORIZATION TOKEN whether the subscription is paused or forwarding, refusing a
token on a request admitted without one (`TOKEN_ON_SESSION_REQUEST` in
`rs/moq-net/src/ietf/publisher.rs`). Superseded 2026-12-01 (maintainer,
/quest-import of [#10144](https://github.com/moq-dev/moq/issues/10144)): a
token on a subscribe-side request joins the session's scope instead, and the
refusal goes, in [the session credential quest](/quest/m3/ietf-session-credential.md).
The bench routes announces under route credentials
(`RouteOptions::with_auth`), which keep their announce scope, so this profile
still stands; it runs once that quest trims the shared request-token
machinery, so it measures what remains.

- Single-token rounds match main; multi-token rounds are 1.5 to
  2.2x slower and grow with tokens times requests. The suspected cost is
  each announce polling its guard on the shared verdict. Profile with
  `samply` or `perf` on the bench before changing anything.

Public API: none. Wire: none.

## Required

- [Session credential on moq-transport requests](/quest/m3/ietf-session-credential.md) - trims the request-token path this profiles
