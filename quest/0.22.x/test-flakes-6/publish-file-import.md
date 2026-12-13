# [S] Make file import teardown tests reliable under load

## Goal

The close, clear and disable cases in `js/publish/src/source/file.test.ts`
reliably verify that tearing down a file source during media import prevents
the first read, including on a cold import during a full JS test run.

## Plan

Local `just ci` on [the relay socket PR](https://github.com/moq-dev/moq/pull/11580)
timed out in the close case after 5 seconds. The clear case took another
2.42 seconds and disable took under 1 ms. The JS sources were unchanged.

Reproduce with a delayed import in the fixture. Check where the first
`import("mediabunny")` spends its time and whether teardown actually overlaps
the import. Drive that boundary explicitly and preserve the assertions on
`Input.canRead` and the published source.
