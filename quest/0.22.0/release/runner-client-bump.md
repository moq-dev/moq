# [S] The runner's Rust client stops stamping every object

## Goal

The moq-dev-rs client in
[englishm/moq-interop-runner](https://github.com/englishm/moq-interop-runner)
runs a moq-tokio that stops attaching a Timestamp property to every object.
Delete this quest once that bump merges.

## Waiting

- englishm/moq-interop-runner: the maintainers merge
  [englishm/moq-interop-runner#231](https://github.com/englishm/moq-interop-runner/pull/231),
  which moves the client to moq-tokio 0.22. Check with
  `gh pr view 231 -R englishm/moq-interop-runner`.

## Plan

The older client adds the property, which third-party subscribers count as
an unexpected extension in `data-subgroup-basic`. The interop audit's standing
approval covers follow-up PRs touching the `moq-dev-*` builds.
