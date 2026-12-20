# [XS] The cache check reads a typed throttled verdict from mbx

## Goal

`kixel-ai/quest`'s `setup-mbx` action, which `.github/actions/rust-cache/action.yml` runs on hosted runners, tells a throttled remote (`503 SlowDown`) from a rejected key by a typed field of `mbx doctor --json` in its "Check the mbx cache" step, not by matching `detail` text. A key or configuration error still fails the job; throttling alone doesn't.

## Plan

The throttling fix ([moq-dev/moq#9986](https://github.com/moq-dev/moq/pull/9986)) raises `MBX_HTTP_RETRIES` to 6, so the probe waits up to about 50 s before failing. That cuts the failures without telling the two apart: `mbx doctor --json` reports both as `{"severity":"fail","name":"remote","detail":"…"}`.

The probe now lives upstream, and `setup-mbx`'s `probe-retries` input defaults to 6 (exported as `MBX_HTTP_RETRIES`). When mbx ships the verdict ([discussion #1044](https://github.com/jdx/mr-boxington/discussions/1044)): have `setup-mbx` read it ([kixel-ai/quest#1795](https://github.com/kixel-ai/quest/issues/1795)), bump its pin in `rust-cache/action.yml`, and pass a lower `probe-retries` there if the verdict makes six unnecessary.

If [Verify the shared R2 Rust cache](/quest/0.22.0/ci/mbx-b2-verify.md) confirms `503 SlowDown` throttling no longer occurs after `mbx-public` moves to R2, pass a lower `probe-retries` to `setup-mbx` in `.github/actions/rust-cache/action.yml` and close this quest without waiting on upstream.

## Waiting

- jdx/mr-boxington: `mbx doctor --json` reports a throttled remote separately from an unusable one. Check [discussion #1044](https://github.com/jdx/mr-boxington/discussions/1044) or the mbx release notes.

## Related

- [Verify the shared R2 Rust cache](/quest/0.22.0/ci/mbx-b2-verify.md) - verifies the shared R2 `mbx-public` cache and confirms SlowDown throttling is gone
