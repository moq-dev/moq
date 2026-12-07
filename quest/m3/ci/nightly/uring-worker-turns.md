# [S] moq-uring's single-socket worker turn regains its 12-04 speed

## Goal

`worker_turns/sockets-1/8` in `rs/moq-uring/benches/worker_turns.rs` returns to
its 12-04 speed, or the PR accepts the slowdown with a measured reason, so the
next `Nightly (Rust shared bench targets)` reports no regression here.

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`): +17.7% (rounds +17.7%, +26.1%, +16.8%), paired against
`01c79c6a8a`. moq-uring commits in the window:
[moq-dev/moq#10685](https://github.com/moq-dev/moq/pull/10685) (`05ecdc6cca`,
semver fences on moq-uring, tokio, and relay),
[moq-dev/moq#10684](https://github.com/moq-dev/moq/pull/10684) (`da99af2570`),
and [moq-dev/moq#10651](https://github.com/moq-dev/moq/pull/10651)
(`cb98f74a00`, handle lifecycle tests). kio did not change. Only the one-socket,
burst-8 cell moved, so look for fixed per-turn cost a fence added (an extra
indirection, a boxed or dynamic call, a lost inline). Bisect with paired runs
on an x86 or ARM host that has io_uring, then fix or accept with numbers.

Public API: none. Wire: none.
