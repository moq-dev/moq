# [S] JS reconnect lets only established sessions reset a finite retry window

## Goal

`@moq/net`'s reload gives up once a finite retry window runs out when every
replacement connects but closes before the peer accepts its credential,
however long each refusal takes. As in `rs/moq-net/src/reconnect.rs`, only a
session that was established and stayed past the healthy bar resets the
backoff and the window. Established means the peer accepted its credential,
or drained it with a GOAWAY, or, on versions with no credential answer
(moq-lite-03/04), the session stayed up past the healthy bar. GOAWAY
migration and the silent-version behavior stay as they are.

## Plan

Imported 2026-12-17 from [#12100](https://github.com/moq-dev/moq/issues/12100).
In `js/net/src/connection/reload.ts`, `connected = now()` is stamped when the
transport connects, before the credential answer. `#recover(connected)` then
clears `#delay` and `#deadline` on elapsed time alone. Once the URL has been
established, a replacement refused two seconds after connecting looks healthy
under a one-second bar, so the client retries forever. Rust gates the same
reset on establishment in `Reconnect::end`:
`live.stage.established() && !looped && self.retry.settle(now, tenure, &pacing)`.

- Make `#recover` check establishment itself, from the session it is given
  (accepted, draining, or silent auth past the bar), so every call site is
  gated by one rule: through `#retry`, and the direct calls after leaving the
  WebSocket fallback and after a GOAWAY migration. Those direct calls already
  follow establishment, since the probe and the drain race start only after
  acceptance, a GOAWAY, or the silent-auth bar, so the gate leaves them
  unchanged. Reset only for an established session past the healthy bar, and
  keep tenure measured from connect, as Rust's `live.since` is, so both sides
  agree.
- Tests on simulated time in `js/net/src/connection/reload.test.ts`, with a
  1 s healthy bar and a 5 s retry window:
  - Repeated replacements refused 2 s after connecting give up once the
    window passes.
  - An accepted replacement that stays healthy still resets the window.
  - On a silent-auth version, a session past the bar still resets it.
  - A GOAWAY still establishes and migrates.
  - A slow refusal over the WebSocket fallback, through the ordinary retry
    path, gives up once the window passes.

  See the first case fail on `main`.

Open PR [#11945](https://github.com/moq-dev/moq/pull/11945) also edits
`reload.ts`, so whichever lands second merges the other.

Public API: none. Wire: none.

## Closes

- [#12100](https://github.com/moq-dev/moq/issues/12100)
