# [M] Wake only the kio waiters whose keys are ready

## Goal

Use opt-in, decidable `WaitKey` predicates on today's `&Waiter` to cut
redundant polls on profiled hot waits. Keep every `poll_*` signature intact.

## Plan

The maintainer accepted the split verdict of [#14870](https://github.com/moq-dev/moq/pull/14870)
on [#13169](https://github.com/moq-dev/moq/issues/13169). Keep selective
wakes and drop the breaking `Poll::Pending(WaitToken)` migration. Keys alone
took 17× fewer instructions when 1 of 128 waiters was ready. Two keyed waits
cut relay session instructions per delivered group by 3.1–3.7% in
`just bench-fanout`. Waking everyone cost more with keys.

1. Re-profile after the [Rust cutover](/quest/0.23/moq-net-redesign/cutover-rs.md)
   removes the old track model. Start with the equivalents of
   `Cursor::poll_finished` (track end or abort) and the track-abort side of
   `fill::poll_requested` (keep fill queue and close notifications intact).
   Retarget only to waits that still wake needlessly in the profile. If none
   remain, report the measurements and retire this quest without adding API.
2. Let those callers register monotone keys with `kio` on the borrowed waiter.
   Recheck after registration. Keep wake-all as the default.
3. Repeat the spike's bounded `klaw` check for lost wakes across registration,
   mutation and close. It verified the protocol. Test each key separately
   against the full readiness condition. The spike's `DropCursor` silently
   lost a wake because an upstream answer or a moving live edge could change
   the reader's window without changing the drops ledger revision. Keep
   such composite waits on wake-all.
4. Compare paired selective and all-ready instruction counts and relay
   sessions on the current engine. Keep conversions that improve measured
   workloads and check unkeyed callers for regressions.

Public API: additive opt-in keys only. No changes to existing `&Waiter` or
`poll_*` signatures. Wire: none.
