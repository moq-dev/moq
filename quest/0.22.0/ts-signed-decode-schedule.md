# [L] TS export schedules declared leading frames on signed decode times

## Goal

`moq export ts` spaces the leading frames of a declared rendition's group by its frame period even when the group presents from PTS 0: the first group of a stream starting at zero, or the first after a timeline restart to zero. Every other group already gets that spacing. The leading frames' DTS fall before the timeline's zero. The schedule, the jitter buffer, and the PCR then time them at those signed decode times, rather than clamping them to zero a tick apart. Padded and unpadded output both keep each unit's T-STD buffer model exact, the PCR never passes a unit's DTS, and the wire PTS and DTS stay the source's (the 33-bit fields wrap below zero as they do today).

## Plan

Found in review round 2 of [moq-dev/moq#11476](https://github.com/moq-dev/moq/pull/11476), which spaces declared leading frames by the frame period. `Track::release` (`rs/moq-mux/src/container/ts/export.rs`) floors the declared clock at zero (`DeclaredClock::floor`), because `Track::push` clamps a negative DTS to zero before keying the jitter buffer (`release_key`), and `schedule::Timing::decode` is unsigned nanoseconds. Without that floor, frame-period leading DTS at the timeline's start would all be scheduled at zero, decoding up to `depth` frame periods late in the T-STD.

- Carry signed decode times from `Track::push` through `release_key`, the jitter key, `schedule::Timing`, and the PCR. A common offset, the most any leading frame can precede zero (`depth * step`, bounded by `MAX_REORDER`), is the least intrusive shape: it keeps the schedule unsigned and subtracts the offset only where the PCR is written. The PCR then starts below the first DTS, wrapping in its 33-bit base as the DTS does.
- Then drop the zero floor in `Track::release` (keep the last-DTS floor) and the "tick apart at the timeline's zero" cases. Those are `export_declared_reorder_decodes_each_group_from_its_frames` in `export_test.rs`, the PTS-0 note in `test/ts/holes.py` and `test/ts/README.md`, and the doc comment on `Track::push`.
- Verify with a padded export of a B-pyramid presenting from PTS 0, checking T-STD compliance (`test/ts/`'s compliance checks) and that the first group's leading DTS step one frame period apart.

Public API: none. Wire: none.
