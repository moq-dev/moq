# [S] moq-sock publishes as kuic-sock

## Goal

`rs/moq-sock` is renamed in place to `kuic-sock` (`kuic_sock`) before the
`0.22.0` cut, on its own version line like `kuic` and `kongest`, so the 0.22
line publishes and depends on the final name and never publishes
`moq-sock` 0.22.0. `moq-sock` gets a final pointer release through
[retired names](/quest/m3/release/retired-names.md).

## Plan

Decided 2026-11-30 (maintainer, /quest-plan on splitting work into other
repositories):

- ✅ Rename `moq-sock` to `kuic-sock` before the cut (rejected: keeping
  `moq-sock`; the name `ksock`; folding it into `kuic` as a module, since
  kuic is sans-IO and takes no libc, socket2, windows-sys, or thread
  dependencies). It is kuic's socket layer (reuseport sharding by QUIC
  connection id, the quinn-udp fork, fd handoff, and the QUIC/WebRTC demux),
  and the name groups it with kuic in search. Renaming now is cheap:
  `moq-sock` 0.2.0 needs a pointer release either way, and after the cut it
  would also carry a 0.22.0.
- ✅ `kongest` keeps its name (rejected: `kuic-congest`, `kuic-cc`).
- ✅ The QUIC stack stays in this repository (rejected: moving kuic, kongest,
  kuic-sock, and qmux to moq-dev/kuic after the cut). In 2026-11, 71 of the
  117 commits that changed kuic or kongest also changed moq-tokio,
  moq-uring, moq-relay, moq-net, or qmux, so a separate repository would turn
  most kuic changes into publish-then-bump round trips.

Agent decisions:

- Follow [moq-dev/moq#9996](https://github.com/moq-dev/moq/pull/9996),
  which renamed `moq-quic` and `moq-congestion` in place: workspace and
  `nix/Cargo.nix` entries, hakari, workflows, benches, docs, and quests that
  name the crate. Add `kuic-sock` to `version.json`'s rust exemptions and
  restart it at `0.1.0`. Treat it as a first publish: add it to the
  token-backed first publishes in the [cut](/quest/m3/release/cut.md) and to
  [crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md)'s
  `Waiting` list, not its already-published list.
- Update `BREAKING.md`'s audit row to `moq-sock` 0.2.0 -> `kuic-sock` 0.1.0,
  noting that the API diff looks up baselines by crate name, so the cut
  compares the two by hand.
- Land after [moq-dev/moq#9969](https://github.com/moq-dev/moq/pull/9969),
  which moves `Admission` into `moq_sock::admission`, or rename on top of it
  if it is still open, so neither redoes the other.

Public API: breaking. `moq_sock` becomes `kuic_sock` with the same API, and
moq-tokio's `Workers::from_group` and `Workers::sockets` name
`kuic_sock::shard::Bound`; the PR's Impact section names every moq-tokio,
moq-uring, and moq-relay item that exposes moq-sock types. Wire: none.
