# [S] Fix the flaky test moq-lite-05-fetch-reads-a-group-the-publisher-never-cached

## Goal

Fix `@moq/net fill: moq-lite-05 FETCH reads a group the publisher never cached, and NotFound for one it lacks` so it passes reliably, or delete it, and remove its skip.
quest land watch disabled it after the land fixer judged it flaky in
more than one `merge_group` build.

Failing jobs:

- [Job 1](https://github.com/moq-dev/moq/actions/runs/47558991671/job/145795645254)
- [Job 2](https://github.com/moq-dev/moq/actions/runs/47608460174/job/145952421751)
