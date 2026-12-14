# [M] JS fastest-reader pacing

## Goal

`@moq/net` paces a group's upstream stream by its fastest reader like the
native path: it stops reading once a window past the fastest reader is
buffered, so stream flow control pushes back to the publisher, on WebTransport
and on the JS qmux receiver.

## Plan

Planned 2026-11-02 (maintainer, follow-up planning after the 2026-11-02 /quest-complete run): JS parity moves out of the m1
[fastest-reader quest](https://github.com/moq-dev/moq/pull/7664), so the m1
cut does not wait on browsers. The JS qmux receiver could pace today but
follows the browser, so one design covers both.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11095](https://github.com/moq-dev/moq/issues/11095)): ✅ fold local/flight group writer pacing (`Group.Producer.ready()`, mirroring Rust's `poll_ready`, deferred from [moq-dev/moq#10990](https://github.com/moq-dev/moq/pull/10990)) into this quest so upstream wire ingest and local/flight writers share one pacing design (rejected: splitting out `Group.Producer.ready()` now for zero active JS callers). The local/flight half does not depend on WebTransport receive credit and can split out earlier if a JS archive/flight producer ever needs it before `w3c/webtransport` ships receive credit.

## Required

- [Browsers expose WebTransport receive credit](/quest/parked/browser-receive-credit.md) - the page can tell how much credit an unread stream holds

## Closes

- [#11095](https://github.com/moq-dev/moq/issues/11095)
