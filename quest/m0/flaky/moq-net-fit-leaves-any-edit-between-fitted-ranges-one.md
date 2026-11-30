# [S] Fix the flaky test moq-net-fit-leaves-any-edit-between-fitted-ranges-one

## Goal

Fix `@moq/net fit leaves any edit between fitted ranges one message` so it passes reliably, or delete it, and remove its skip.
quest land watch disabled it after the land fixer judged it flaky in
more than one `merge_group` build.

Failing jobs:

- [Job 1](https://github.com/moq-dev/moq/actions/runs/46184488329/job/141101214956)
- [Job 2](https://github.com/moq-dev/moq/actions/runs/46184488329/job/141101653026)
- [Job 3](https://github.com/moq-dev/moq/runs/141101692013)
- [Job 4](https://github.com/moq-dev/moq/actions/runs/46323198868/job/141535866137)
