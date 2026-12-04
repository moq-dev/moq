# [S] A lite-07 subscriber never reaches Synced before the tracks the publisher listed

## Goal

`lite07 rust -> rust` in `just test interop --all` never fails `wrong listing: []`: a
subscriber following a broadcast through a relay sees `Synced` only after every track the
publisher had already listed.

## Plan

Seen once on [moq-dev/moq#10495](https://github.com/moq-dev/moq/pull/10495)'s head
(`6977799fef`); an immediate rerun passed. The Rust publisher
(`test/interop/clients/rust/lite07.rs`) creates `clock`, `spare`, and its datagram tracks on
a hidden route before announcing; the subscriber follows the path through the relay and reads
`broadcast.tracks()` until `Synced`, and got `Synced` with nothing listed. So the relay's
listing, or the subscriber's front, reported synced before the publisher's tracks arrived.
The JS counterpart was fixed in [moq-dev/moq#9813](https://github.com/moq-dev/moq/pull/9813).

Reproduce by delaying only the relay's forwarding of the publisher's track listing (for
example an injected delay in the relay's `TRACKS` path), not by loading the host. If two
forced-delay runs stay green and reading finds no ordering gap, delete this quest.

Public API: none. Wire: none.

## Closes

- [#10557](https://github.com/moq-dev/moq/issues/10557)
