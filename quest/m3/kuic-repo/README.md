# MoQ's transports live in moq-dev/kuic

## Goal

moq-dev/kuic holds and publishes on crates.io `kuic` (QUIC), `kongest`
(congestion control), `kuic-sock` (today's `moq-sock`: sockets, reuseport
sharding, GSO/GRO, fd handoff), and `qmux`. moq-tokio, moq-uring, and
moq-relay depend on them by crates.io version, and the transport quests are
planned in kuic's quest tree, where they run in parallel with this
repository's work.

Non-goals: moving `kio` or `moq-crypto`, which kuic and qmux take from
crates.io;
moving moq-tokio or moq-uring, the runtimes that drive these crates; moving
`js/qmux` (`@moq/qmux`), which stays in this repository's JS workspace.

## Plan

Decided 2026-11-30 (maintainer, /quest-plan on splitting work into other
repositories):

- ✅ Split the transports into their own repository, in m3 after the cut
  (rejected: keeping them here, as the 2026-11-29
  [kodecs](/quest/m2/kodecs/README.md) plan did when it renamed them in
  place; extracting only a shared transport-trait crate). About 35 quests
  (QUIC multipath, user-space TCP, the `quic-*` and `perf/quic-*` quests, the
  quinn and SCReAM vendor syncs) change only these crates. The cost: work
  that spans kuic and moq-tokio or moq-uring, such as
  [paths-linux](/quest/m3/quic-multipath/paths-linux.md) and the
  [relay fast path](/quest/m4/relay-fast-path/quic-engine.md), lands in kuic
  first and reaches moq through a version bump.
- ✅ The repository is moq-dev/kuic (rejected: moq-dev/transport, vague and
  close to the IETF moq-transport name; kixel-ai/kuic).
- ✅ `moq-sock` becomes `kuic-sock`, a sibling crate (rejected: folding it into
  `kuic` as a module; the names `ksock` and `moq-sock`). kuic is sans-IO and
  takes no libc, socket2, windows-sys, or thread dependencies; kuic-sock
  brings all of them. The name groups it with kuic in search, and nothing
  has published under it yet.
- ✅ qmux drops its `moq-net` dependency by exposing its own session API that
  moq-tokio and moq-relay adapt, as moq-tokio adapts kuic in `quic/web` (rejected: a
  shared crate for `moq_net::transport`, which would make moq-net depend on
  the kuic repository, or qmux depend back on moq; keeping qmux here). This
  also puts [qmux-consolidation](/quest/m4/qmux-consolidation/README.md)'s
  sans-IO core unification inside one repository; its handle and
  conformance children span both and are re-planned for the split.

Agent decisions:

- One child per moved crate, as kodecs did, so each lands and publishes on
  its own: [setup](/quest/m3/kuic-repo/setup.md) first, then
  [kuic and kongest](/quest/m3/kuic-repo/kuic.md) together (kuic depends on
  kongest, and they change together), [kuic-sock](/quest/m3/kuic-repo/kuic-sock.md),
  and [qmux](/quest/m3/kuic-repo/qmux.md) after its
  [own API](/quest/m3/kuic-repo/qmux-api.md).
- kuic and qmux take `kio` and `moq-crypto` (175 lines of rind glue) from
  crates.io, so no third repository is needed. `kio` already keeps its own
  version line; `moq-crypto` rides moq's shared minor and was unpublished in
  2026-11, so [the kuic move](/quest/m3/kuic-repo/kuic.md) first gives it its
  own version line and publishes it.
- `js/qmux` stays: it lives in the JS workspace beside `@moq/net`, and
  qmux-consolidation's Rust-to-JS conformance check reads it from this
  repository's checkout.
- A quest moves to kuic's tree when its Goal changes only moved crates; one
  that also changes moq-tokio, moq-uring, or moq-relay stays here and names
  its kuic prerequisite. A quest also stays here while a quest staying here
  lists it under `Required`, or it lists one staying here, since `Required`
  can't cross repositories; it moves once that link clears. A quest covering
  both sides, such as the [quinn vendor sync](/quest/m3/vendor-sync/quinn.md),
  is split so each repository keeps its part. Each move quest sorts its own
  crate's quests against the code at move time.
- Each move PR removes its crate from this repository's `version.json`
  exemptions, [crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md),
  and the [feature review](/quest/m3/release/feature-flags.md)'s lists in the
  same PR, since `just version` rejects an exemption for a crate outside the
  workspace.

This README's own work, once every child has merged: confirm `rs/` holds
none of the moved crates and nothing in this repository still names them
except as crates.io dependencies.

## Required

- [Release cut](/quest/m3/release/cut.md) - 0.22.0 ships with these crates in place, and the `moq-sock` rename and qmux's new API are breaking

## Related

- [moq-wire-crate](/quest/m3/moq-wire-crate.md) - the other moq-net split, which moves the wire layer up while `moq_net::transport` stays
- [qmux-consolidation](/quest/m4/qmux-consolidation/README.md) - unifies qmux and kuic once both live in moq-dev/kuic
