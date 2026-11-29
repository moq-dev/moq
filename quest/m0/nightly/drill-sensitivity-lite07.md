# [XS] The fetch-never-sent drill mutation targets lite-07's range fills

## Goal

`just test drill-sensitivity` passes on a scheduled Nightly on `main`: the `fetch-never-sent` mutation again breaks a cluster drill, so the drills still detect a relay that never asks upstream for a group it skipped.

## Plan

Found by the Nightly triage of 2026-11-29 (run [46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323), `Tests (test drill-sensitivity)`). [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) pinned `bursts_cross_a_cluster` to lite-07. On lite-07, a skipped group is recovered through one-shot bounded SUBSCRIBEs (`RangeFills`, `rs/moq-net/src/lite/subscriber/fills.rs`) rather than the FETCH stream the mutation blocks. The patch still applies, but the drill never runs the code it changes. Bisect: the mutation fails the drill on #9848's parent and no longer does on #9848.

Point the mutation (under `test/drill/mutations/`) at lite-07's recovery. `RangeFills` adds owed groups to the upstream subscription, and opens a separate one-shot `Recovery` subscription only for groups already dropped as stale or accounted for. A stalled `Recovery` also hands its fills back to FETCH one key at a time (`walking`/`take_walks` in `fills.rs`). Find which of these three paths the drill's skipped group takes, and block that one (or all). A FETCH mutation against `bursts_cross_a_transport_peer` can stay if that drill still exercises FETCH. Draft [moq-dev/moq#9943](https://github.com/moq-dev/moq/pull/9943) edits the same patch file but only moves its hunk; coordinate with it or rebase onto it.
