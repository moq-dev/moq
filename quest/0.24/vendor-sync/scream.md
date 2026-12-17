# [XS] kongest's SCReAMv2 follows its draft and reference

## Goal

kongest's `scream` carries every fix to its queue-delay target path
from newer revisions of draft-ietf-ccwg-rfc8298bis-screamv2 and from
[EricssonResearch/scream](https://github.com/EricssonResearch/scream)'s
`ScreamV2Tx.cpp`, each ported with its test or recorded as not applying, and
`rs/kongest/src/scream.rs`'s module doc names the draft revision and
reference commit checked.

## Plan

Recurring child of the [vendor sync](/quest/0.24/vendor-sync/README.md), which
says how each run works and recurs.

Last checked 2026-12-14 ([moq-dev/moq#11761](https://github.com/moq-dev/moq/pull/11761)):
draft-ietf-ccwg-rfc8298bis-screamv2-03 and the reference's `master` at
[`eef9e367`](https://github.com/EricssonResearch/scream/commit/eef9e3672347a2f8bcdbfe2015cf42f4a20fe825).
Resume from both, comparing `code/ScreamV2Tx.cpp` and the draft separately.

Settled 2026-12-14 (afk, /quest-afk): the reference already had jitter
filtering at the previous baseline, so it is not new. It uses different tuning
than the draft (a 30 ms sampling cap and 200 RTTs after congestion versus
25 ms and 100); keep the draft's constants. Draft -03 counts delay backoff as
congestion and matches the two-datagram minimum. Keep taking `scl_t` after the
reduction, as its comment suggests, and track the lowest window across
reductions, as the reference does.

Only the queue-delay target path is ported, so a fix confined to L4S,
competing-flow compensation (including experimental adaptive targets), media
queues, or RTCP parsing (QUIC supplies feedback) does not apply. SCReAMv2 is
a [realtime uplink bake-off](/quest/0.24/quic-realtime.md) candidate; drop
this child if the bake-off deletes it.

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run once per release cycle
