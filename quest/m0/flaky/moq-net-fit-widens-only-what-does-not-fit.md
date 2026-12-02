# [S] Fix the flaky test moq-net-fit-widens-only-what-does-not-fit

## Goal

Fix `@moq/net fit widens only what does not fit` so it passes reliably, or delete it, and remove its skip.
quest land watch disabled it after the land fixer judged it flaky in
more than one `merge_group` build.

Failing jobs:

- [Job 1](https://github.com/moq-dev/moq/actions/runs/45749190534/job/139672596650)
- [Job 2](https://github.com/moq-dev/moq/actions/runs/45749190534/job/139673923061)
- [Job 3](https://github.com/moq-dev/moq/runs/139674057075)
- [Job 4](https://github.com/moq-dev/moq/actions/runs/46573847161/job/142391294645)
- [Job 5](https://github.com/moq-dev/moq/actions/runs/46575590292/job/142397140495)
- [Job 6](https://github.com/moq-dev/moq/actions/runs/46797645910/job/143175597929)
