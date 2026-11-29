# [M] Investigate scheduled Smoke / Upstream Docker interoperability

## Goal

Kixel Quest measured what the Plan lists and filed it here on its own. For each finding:

1. Diagnose its cause, starting from the culprit's diff and sessions where it has them.
2. Have a second session, one that did not write the diagnosis, try to refute it, and diagnose again when it does.
3. Fix it, accept it with the reason recorded in this Plan, or improve on it further. A fix carries the measurement that shows it.

Then look past the finding: make the related improvements the diagnosis turns up where they fit here, and add the rest as follow-up quests.

## Plan

Each finding keeps the comment Kixel Quest finds it by, so a later run that sees it again adds its sighting here instead of filing it anew.

### `scheduled Smoke / Upstream Docker interoperability`: failure

<!-- kixel.quest finding {"series":"scheduled Smoke / Upstream Docker interoperability","culprit":null} -->

- Series: [`scheduled Smoke / Upstream Docker interoperability`](https://github.com/moq-dev/moq/actions/runs/46285975818/attempts/1).
- 2026-11-29: 1 against a baseline of 0, +1, at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Failed in run 46285975818 attempt 1; it last passed in run 46240142071, and the commits since are https://github.com/moq-dev/moq/compare/fd60441e649b5a2b2684d9423d12ed8482ffd7d2...3be969a376c0b2b8e45daafc8056eae16e2c0d77.
