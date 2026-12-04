# [S] Count payload when first sent

## Goal

`moq-net`'s stats report, beside `Presence::sent_bytes`, a cumulative payload
counter credited when each payload byte is first transmitted rather than when
it is acknowledged. Media on a stream reset before its ACK still counts as
payload, retransmits stay out of it, and it shares `wire_tx`'s reporting
boundary (bytes only queued in QUIC don't count), so `wire_tx` minus it is
transport overhead alone.

Non-goals: changing `sent_bytes` in place; per-track breakdowns.

## Plan

Decided 2026-11-30 (maintainer, `/quest-plan` of a downstream dashboard's
follow-ups): ✅ upstream, as a generic session stat (rejected: dropping the
overhead ratio). A dashboard showing `wire_tx - sent_bytes` as overhead reads
25%+ whenever streams are reset, because `Ack::Ended`
(`rs/moq-net/src/coding/writer.rs`) never credits payload `wire_tx` already
counted. Stale skips, track switches, and subscribers leaving all reset streams.

- A new optional field on `Presence` (`#[non_exhaustive]`, `#[serde(default)]`),
  so older readers ignore it and newer readers can tell an old peer by its
  absence. Document how it differs from `sent_bytes` in `stats.rs`'s field list.
- Overhead is `wire_tx` minus the counter only where the counter covers every
  session whose `wire_tx` is in the row or window; a merged row mixing older
  peers (no counter) reports overhead as unavailable, not the partial
  difference. Document that rule beside the field.
- Decode it in `@moq/stats`'s `PresenceSchema` in the same change, keeping a
  missing counter distinct from zero.
- Non-breaking, so it ships in a patch after `0.22.0`; it belongs in m2 only if
  a lite-07 or API change forces it.
- Test: a stream reset after its frames were sent but before their ACK leaves
  them counted, and a retransmit adds to `wire_tx` but not to the counter.

Resume from branch `quest/m3/payload-send-counter` (closed draft
[moq-dev/moq#10134](https://github.com/moq-dev/moq/pull/10134)), which
implements this and awaits `/quest-review`.

Decided 2026-12-01 (maintainer, /quest-import of
[#10150](https://github.com/moq-dev/moq/issues/10150)): ✅ keep the branch's
names `Presence::transmitted_bytes`, `poll::SendStream::unsent`, and
`kuic::send::Stream::sent_len` (rejected: renaming the field `payload_tx`,
which pairs with `wire_tx` but drifts from its siblings' `*_bytes`).
"Sent" already means acknowledged in `sent_bytes`, and `transmitted` is how
QUIC describes a packet going out.

Kept from the branch:

- The transport query returns a byte count (`unsent(&offset) -> u64`,
  defaulting to `0` for a transport that cannot see transmissions), not a
  per-offset bool, which would resolve only at frame ends and leave the sent
  part of a reset frame, often a keyframe, as overhead.
- `Presence::default()` is `Some(0)` so accumulators start known, while a
  missing serde field stays `None`, and `Presence::add` yields `None` once
  either side lacks it.
- Presence tracks rebase `wire_*` to the hold but not `transmitted_bytes`,
  matching `sent_bytes`; overhead is read from deltas, so the offset cancels.

## Closes

- [#10150](https://github.com/moq-dev/moq/issues/10150) - count payload when it first goes out, beside sent_bytes
