# [S] Read appended optional parameters as an addition in the JS API diff

## Goal

`just api-diff js` reads a signature that only appends optional parameters (such as `constructor();` becoming `constructor(options?: Origin.ProducerOptions);` on `@moq/net`'s `Origin.Producer`) as an addition, not a break, so Nightly's `--deny` and `main`'s merge-queue API diff stop refusing it. Non-goals: other signature changes (a new required parameter, a narrowed type, or a reordered one) still break.

## Plan

Found by [moq-dev/moq#11336](https://github.com/moq-dev/moq/pull/11336): Nightly's `api-diff` (run `48674357925`) reports `@moq/net` against `0.22.1` as a break for this change alone, which would refuse every `main` group changing `@moq/net`'s API report once the queue gates on it.

- In `sh/api-diff/breaks.awk`, for `lang == "js"`, pair a removed line with the added line that replaces it; when both declare the same function, method, or constructor and the new parameter list is the old one plus only `name?: T` parameters (with the same return type), judge the pair as an addition.
- Cover the `constructor()` case, a method gaining a trailing optional parameter, and a new required parameter (still a break) in `sh/api-diff/breaks.test.sh`.

## Related

- [api-diff-js-declare](/quest/0.22.0/api-diff-js-declare.md) - also edits the JS diff's false breaks
