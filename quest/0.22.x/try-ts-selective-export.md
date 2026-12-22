# [XS] Try and promote selective MPEG-TS export

## Goal

Selective TS export from [#11923](https://github.com/moq-dev/moq/pull/11923)
(`moq ... export ts --track video --track audio:lang=eng`) is proven on a
multilingual feed through to a receiving site's decoder, and the maintainer
shares the example and the measured bandwidth savings. Then this quest is
removed.

Non-goals: export changes unless the trial finds a bug. File an issue for any
bug found.

## Plan

Imported 2026-12-17 from [#12018](https://github.com/moq-dev/moq/issues/12018).
The [initial trial](https://github.com/moq-dev/moq/pull/11923#issuecomment-7706840012)
verified the reduced PMT and the relay savings. What remains is the site's
decoder receiving the reduced PMT, which the field tester who volunteered on
[#12041](https://github.com/moq-dev/moq/issues/12041) was asked to try on the
issue. Ask for nothing more.

Public API: none. Wire: none.

## Waiting

- Field tester: reports on [#12018](https://github.com/moq-dev/moq/issues/12018) that a receiving site's decoder took the reduced PMT from `export ts --track video --track audio:lang=eng`, with the bandwidth saved. Check the issue's comments.
- Maintainer (action): once confirmed, share the example and measured savings to promote selective TS export, then delete this quest.

## Closes

- [#12018](https://github.com/moq-dev/moq/issues/12018)
