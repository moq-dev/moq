# [XS] Retire the web-transport JS qmux

## Goal

moq-dev/web-transport stops publishing `@moq/qmux` and
`@moq/web-socket-stream` before the cut publishes `@moq/qmux` from this
repository. Once that release is on npm, `@moq/web-socket-stream` is
deprecated there with a pointer to `@moq/qmux`.

Check with `npm view @moq/qmux repository` (names moq-dev/moq) and
`npm view @moq/web-socket-stream deprecated`.

## Plan

After publication, a maintainer with npm rights runs:

- `npm deprecate @moq/web-socket-stream "Folded into @moq/qmux; see https://github.com/moq-dev/moq/blob/main/js/qmux/MIGRATE.md"`.

Decided 2026-11-08 (maintainer, /quest-unblock): ✅ freeze at the cut
(rejected: freeze now; skip), alongside
qmux-rs-retire. The freeze is a PR
an agent opens; only merging it and the npm deprecation need the maintainer.

## Waiting

- Maintainer (action): with npm rights, run `npm deprecate @moq/web-socket-stream` as above (`moq-dev/web-transport#720` already stopped publishing `@moq/qmux` and `@moq/web-socket-stream`, and `npm view @moq/qmux repository` already names `moq-dev/moq`; an agent has no npm rights). Done when `npm view @moq/web-socket-stream deprecated` is set.
