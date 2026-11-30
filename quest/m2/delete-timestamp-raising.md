# [S] Delete the timestamp-raising code lite-05/06 no longer needs

## Goal

`moq-net` holds no code that raises or clamps a frame timestamp below an earlier one in its group.
Only a lite-05/06 copy ever held such a decrease, and since
[drop-lite06-rekey-and-timestamps](https://github.com/moq-dev/moq/pull/9954) a lite-05/06 copy
carries no received timestamps, while `group::Producer::write_frame` refuses a decrease on every
other path.

[timestamp-ids-legacy-edges](/quest/m2/timestamp-ids-legacy-edges.md) is left accurate: rewritten
to what still applies, or deleted if nothing does.

## Plan

Decided 2026-11-29 (maintainer, [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)):
✅ delete the raising chain in its own PR after #9954 lands (rejected: deleting it in #9954, to keep
that diff reviewable).

Delete, in `rs/moq-net`:

- `lite::Clock::resume_above` and the `floor` it raises (`src/lite/group.rs`), so lite-07's
  `encode_delta` sends each frame's own delta.
- `resume_clock` (`src/lite/publisher.rs`): its callers build `lite::Clock::new` directly.
- `group::Consumer::highest_below` and `shed_high` (`src/model/group.rs`).
- The `prior.max(timestamp)` guard in `ietf::publisher`'s `TimedIds::next`, keeping its handling of
  tied timestamps, which draft-lcurley-moq-timestamp still allows.
- The tests that pin the raising, and every doc comment naming a lite-05/06 decrease.

And their mirrors: `js/net`'s `rideAbove` and the `floor` its lite publisher tracks
(`src/lite/publisher.ts`), and the relay-raises sentences in `drafts/draft-lcurley-moq-lite.md`
(a Group's timestamps never decrease) and `drafts/draft-lcurley-moq-timestamp.md`, keeping the rule
that a publisher never writes a decrease.

For timestamp-ids-legacy-edges: its second case (a lite-05/06 group whose timestamps decrease) is
moot, so drop it. Its first case (a draft-23 subscription bounded before a missing object, served
from a draft-22 copy without a gap mark) is untouched by #9954: keep it unless the draft-18..22
path is gone by then, in which case delete the quest.

Public API: none (all `pub(crate)` or module-private). Wire: none.

## Related

- [timestamp-ids-legacy-edges](/quest/m2/timestamp-ids-legacy-edges.md) - its lite-05/06 case
  became moot here
