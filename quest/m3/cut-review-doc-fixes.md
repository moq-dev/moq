# [S] Fix the 0.22 review's stale docs and the cancelled reject close

## Goal

The docs the 0.22 API and feature reviews found stale say what `main` does, and a
cancelled `moq-tokio` WebTransport `Request::reject` still closes the session.

## Plan

Docs ([moq-dev/moq#10380](https://github.com/moq-dev/moq/pull/10380),
[moq-dev/moq#10382](https://github.com/moq-dev/moq/pull/10382)):

- `rs/moq-mux/MIGRATE.md` "Shared H.265 SPS parsing" still points callers at
  `codec::h265::Sps::parse` and `VideoSignal`, which
  [moq-dev/moq#10179](https://github.com/moq-dev/moq/pull/10179) made private: replace it
  with a removal note pointing at `kodecs-h265`.
- The 0.22 migration note for `web::Session::send_datagram` says a lost connection reports
  `web::Error::Datagram`; an application close maps to `web::Error::Closed` or `Http3`
  (`rs/moq-tokio/src/quic/web/session.rs`, `web/error.rs`). Correct it. If the cut's
  [migration audit](/quest/m3/release/migrate-audit.md) runs first, it fixes the sentence
  there instead.
- `doc/bin/cli.md` (`export health`) says a browser report has no `uptime`;
  [moq-dev/moq#10414](https://github.com/moq-dev/moq/pull/10414) writes it. Drop the aside.
- `doc/concept/stats.md`: say that no shipping browser exposes WebTransport `bytesSent` or
  loss counters today, so a browser publisher's loss and headroom grade `unknown`.

Code ([moq-dev/moq#10558](https://github.com/moq-dev/moq/pull/10558) review):

- `moq-tokio` `Request::reject` (`rs/moq-tokio/src/quic/web/server.rs`) skips its
  H3_NO_ERROR close if the caller cancels the future during its wait for the client's
  acknowledgement. Close on drop too.

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ m3, since only API changes block the
0.22 cut (rejected: m2).

Public API: none. Wire: none.

## Closes

- [#10536](https://github.com/moq-dev/moq/issues/10536)
- [#10560](https://github.com/moq-dev/moq/issues/10560)
