# [L] A frame's bytes return their credit as they are read, not at its seal

## Goal

About 200 concurrent groups, each writing 64 KiB frames over one connection,
arrive losslessly when every reader is slower than its writer. Today they
evict with no paused stream refused, at the default 4 MiB connection window.

A stream mid-frame holds its unsealed bytes' connection credit until the
segment seals, so N such streams in flight at once need N frames of
connection window, less what paused streams hold. [#9210](https://github.com/moq-dev/moq/pull/9210)
sized a paused stream's allowance so any number pause, and the sim at 64 KiB
frames now meets this limit first: about 150 groups pass and 200 evict. The
limit holds for streams that have not paused yet, so no allowance split lifts
it.

## Plan

Possible direction, not decided: return a stream's credit as its bytes are
read, instead of at the seal. The obstacle is that a segment's bytes are
allocated against the origin's budget until it seals (`rs/moq-net/src/model`),
and the lease is released per segment
(`rs/kuic/src/connection/streams/lease.rs`), so crediting earlier means
either the budget charges a segment as it fills or the transport holds
credit for bytes the model already counts. It is a design change of its own,
as [unbounded groups](/quest/0.22.x/unbounded-groups/README.md) made the release
per segment.

Reproduce with `quic_sim::many_groups_carry_their_highest_priorities_losslessly`
(`rs/moq-relay/tests/integration/quic_sim.rs`) at `MANY = 200` and
`LOSSLESS = 200`, reading `BULK` bytes per group instead of 1 MiB so it checks whole
transfers, with the relay's client `live_edges` budget raised to fit
every group (each holds at most `pace::AHEAD`, 16 MiB, ahead of its reader, so
200 need 3.2 GiB; `0` leaves it unbounded). Every track must then arrive whole:
the budget sheds nothing, so an eviction is the credit limit, not priority
shedding. The fix raises `MANY` until a frame's worth of credit per stream no
longer bounds it, or says what bounds it instead.

Whatever lands updates the credit model. Use the
[`verify-credit` skill](/.claude/skills/verify-credit/SKILL.md) while it exists,
then the [Rust credit model](/quest/0.22.0/formal-invariants/quic-and-congestion.md).
Early return changes when credit comes back, and credit held together must
still stay within the window.

Public API: none expected. Wire: none.

## Related

- [`verify-credit` skill](/.claude/skills/verify-credit/SKILL.md) - models the credit this changes
- [Unbounded groups](/quest/0.22.x/unbounded-groups/README.md) - decided the per-segment release
