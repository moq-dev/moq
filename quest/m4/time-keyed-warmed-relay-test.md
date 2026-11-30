# [XS] Test an oldest reader behind a relay copy a latest reader filled first

## Goal

`rs/moq-net/tests/integration/time_keyed_start.rs` covers an oldest-group, key-order reader
of a time-keyed track behind a relay whose copy of the track a latest-group reader filled
first. That reader still gets the track's first group, not a gap below it.

## Plan

Decided 2026-11-24 (maintainer, kixel.ai /quest-run): planned from kixel-ai/kixel.ai#269's follow-ups.
m4, since it is a test nobody waits on: it passes on `main`. Since 2026-11-30 the m0 cut
blocker [relay-lost-range-update](/quest/m0/relay-lost-range-update.md) claims this test as its
zero-delay case, so don't start this quest on its own.

[kixel-ai/kixel.ai#269](https://github.com/kixel-ai/kixel.ai/pull/269) traced it: the relay
lowers its downstream START to 0 for the speculative fill below the copy's start, then sends the
skip of the keys below the first group, and the reader gets the first group. The skip from
[moq-dev/moq#9534](https://github.com/moq-dev/moq/pull/9534) is recorded under the same lock that
creates that group, so it always arrives ahead of the relay's lowered START 0. This test pins
that ordering. It is the only case that covers START below the first group, then the skip.

It passes in isolation, but a loaded downstream run hangs because a relay loses a range
update across the hop. [The m0 quest](/quest/m0/relay-lost-range-update.md) folds this test in
as its zero-delay case, and its PR deletes this quest.

Use two relays, a live track whose first group is appended, and a latest-group reader that
reads that group before the oldest-group reader subscribes. Extend the file's `first_item`
helper or add a case beside it.

Public API: none. Wire: none.

## Related

- [A range update a relay forwards upstream always reaches the upstream relay](/quest/m0/relay-lost-range-update.md) - the loaded case, which folds this one in
- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - covers the `create_group` local and relayed parity case
