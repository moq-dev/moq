# [XS] The cache check reads a typed throttled verdict from mbx

## Goal

`.github/actions/rust-cache/action.yml`'s "Check the cache" step tells a throttled B2 remote (`503 SlowDown`) from a rejected key by a typed field of `mbx doctor --json`, not by matching `detail` text. A key or configuration error still fails the job; throttling alone doesn't.

## Plan

The throttling fix ([moq-dev/moq#9986](https://github.com/moq-dev/moq/pull/9986)) raises `MBX_HTTP_RETRIES` to 6, so the probe waits up to about 50 s before failing. That cuts the failures without telling the two apart: `mbx doctor --json` reports both as `{"severity":"fail","name":"remote","detail":"…"}`.

When mbx ships the verdict ([discussion #1044](https://github.com/jdx/mr-boxington/discussions/1044)): bump mbx in `kixel-ai/dotfiles` (`nix/mbx.nix`, which self-hosted runners and agents share; hosted jobs install the latest), have the step read it, and drop `MBX_HTTP_RETRIES=6` if the verdict makes it unnecessary.

## Waiting

- jdx/mr-boxington: `mbx doctor --json` reports a throttled remote separately from an unusable one. Check [discussion #1044](https://github.com/jdx/mr-boxington/discussions/1044) or the mbx release notes.

## Related

- [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md) - counts SlowDown per Nightly
