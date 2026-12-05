# [S] The OBS source's audio-candidate tests pass again

## Goal

`failed audio candidate preserves playback` and `failed active audio keeps pending
replacement` (`cpp/obs/test/moq-source-test.cpp`) pass on `main` under
`nix develop .#obs -c bash sh/obs/unit.sh plain`, fixed at the cause rather than by a longer
wait.

## Plan

Both tests wait for a replacement audio rendition's consumer to subscribe, which times out
(around lines 1521 and 1571). Reported on a descendant of `main` at `4f3ec018eb`
([moq-dev/moq#10588](https://github.com/moq-dev/moq/pull/10588)'s head). Suspected culprit:
[moq-dev/moq#10576](https://github.com/moq-dev/moq/pull/10576), which joins the OBS
source's audio at the live edge (`DecodeStart::kLatest` in `cpp/obs/src/moq-source.cpp`), so
a replacement candidate may wait for a group that never comes. Unverified.

1. Reproduce on `main`. If it passes there, the failure belongs to
   [moq-dev/moq#10588](https://github.com/moq-dev/moq/pull/10588), which touches the same
   source and tests: fix it there and delete this quest.
2. Otherwise bisect to the culprit and fix the source (or the test's publisher, if it never
   writes the group a Latest join needs).

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ m3, since it does not block the 0.22
cut (rejected: m0).

Public API: none. Wire: none.

## Closes

- [#10623](https://github.com/moq-dev/moq/issues/10623)

## Related

- [A Latest audio join reaches back](https://github.com/moq-dev/moq/pull/10588) - its PR touches the same source and tests
