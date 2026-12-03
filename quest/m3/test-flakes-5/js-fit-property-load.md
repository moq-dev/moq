# [S] js/net's fit property test finishes well inside bun's timeout under load

## Goal

`js/net/src/lite/fit.test.ts` "fit widens only what does not fit" passes under a loaded `just check`, with a margin that doesn't depend on host load. Under `test-changed` it ran 5192 ms against bun's 5000 ms timeout, though alone it passes.

## Plan

Imported 2026-12-03 (maintainer, `/quest-import`) as a child of `test-flakes-5`, from [moq-dev/moq#10463](https://github.com/moq-dev/moq/issues/10463). Seen on [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)'s branch, which doesn't touch `fit`.

Earlier rounds: [moq-dev/moq#10190](https://github.com/moq-dev/moq/pull/10190) disabled it as flaky, and [moq-dev/moq#10294](https://github.com/moq-dev/moq/pull/10294) sped up `fit` and the test. The margin is still too thin.

Measure first: profile one run and find where the 2,000 random cases spend their time. Prefer making `fit` or the oracle cheaper, then fewer cases if the shrunken space still covers the edge cases (state which). Per the epic's rules, no timeout bump. Target a measured run well under half the timeout alone.

Public API: none. Wire: none.

## Closes

- [#10463](https://github.com/moq-dev/moq/issues/10463)
