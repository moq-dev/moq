# [M] moq-sock moves to moq-dev/kuic as kuic-sock

## Goal

`rs/moq-sock` lives in moq-dev/kuic as `kuic-sock`, with its history, published
on crates.io with a trusted publisher. moq-tokio, moq-uring, and moq-relay
depend on `kuic-sock` by version, and `moq-sock` gets a final pointer release.

## Plan

- `git filter-repo --path rs/moq-sock`, restarting at `0.1.0` on its own
  version line. The pointer release keeps the last working code and only
  changes the README and description, following
  [retired names](/quest/m3/release/retired-names.md).
- `demux` (QUIC beside the WebRTC media path) and `fd` (socket handoff) go
  with it: neither depends on MoQ.
- Quests that change only moq-sock move to kuic's tree, such as
  [the AF_XDP backend](/quest/m5/userspace-tcp/xdp.md) if it still lives in
  moq-sock at move time.

Public API: breaking rename, `moq_sock` becomes `kuic_sock` with the same API.
Wire: none.

## Required

- [setup](/quest/m3/kuic-repo/setup.md) - the repository this moves into
