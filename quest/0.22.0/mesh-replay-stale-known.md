# [XS] Drop mesh-replay's known stuck-follow entry now that release ships its fix

## Goal

`test/mesh-replay/script.toml` no longer carries the `[[known]]` `unfed`
`stuck` entry for a follow on an `old` relay during the roll, or keeps it with
evidence that the newest published relay still strands it.

## Plan

The entry waited for a release to ship
[moq-dev/moq#9154](https://github.com/moq-dev/moq/pull/9154) (a reader resumes
on a detour learned after its session closed). That commit is on `release`
since the `0.22.0` cut, and `run.sh` defaults `--old` to the newest published
`moq-relay`, so the entry is likely stale (found by
[release-and-audits](https://github.com/moq-dev/moq/pull/11449) when the
`0.22.0` cut quest it named was retired). Run `test/mesh-replay/run.sh` with
`script.toml` against the newest `moq-relay` release; if the known violation
no longer appears, delete the entry and its comment, otherwise point it at the
quest that owns the remaining bug.
