# [XS] Try and promote SRT passthrough on broadcast equipment

## Goal

`moq import srt --passthrough` and `moq export srt --passthrough`, from
[#11905](https://github.com/moq-dev/moq/pull/11905), are proven with a
broadcast encoder and receiver, and the maintainer shares the working
example. Then this quest is removed.

Non-goals: SRT changes unless the trial finds a bug. The field tester files
any bug as its own issue.

## Plan

Imported 2026-12-17 from [#12041](https://github.com/moq-dev/moq/issues/12041).
A field tester agreed on the issue to run both directions on `main`:

- Import a live contribution feed in a shadow lane, beside one importing the
  same feed from multicast.
- Export to a libsrt receiver graded for byte fidelity, PCR timing and
  TR 101 290 priorities 1 and 2, then to a receiving site's SRT edge.

They will post the commands that worked. Ask for nothing more: the issue
already holds the request.

Public API: none. Wire: none.

## Waiting

- Field tester: posts the trial's results and working commands on [#12041](https://github.com/moq-dev/moq/issues/12041). Check the issue's comments.
- Maintainer (action): once the results confirm playback, share the working example to promote SRT passthrough, then delete this quest.

## Closes

- [#12041](https://github.com/moq-dev/moq/issues/12041)
