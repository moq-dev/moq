# [S] moq-quic, moq-congestion, and moq-opus first publish as kuic, kongest, and kopus

## Goal

The `0.22.0` cut first-publishes the QUIC stack, its congestion controllers,
and the vendored Opus under their new names, `kuic`, `kongest`, and `kopus`,
so no `moq-quic`, `moq-congestion`, or `moq-opus` ever reaches crates.io and
none of them needs a pointer release. All three stay in this repository for
now: kuic and kongest permanently, kopus until
[kodecs](/quest/m2/kodecs/kopus.md) moves it, which may land first and take
the rename with it.

Non-goals: moving any crate out of the repository, changing any API beyond
the crate names, and renaming crates already on crates.io (`moq-vaapi`,
`moq-nvenc`, and `moq-v4l` are renamed when they move to
[kodecs](/quest/m2/kodecs/README.md)).

## Plan

Decided 2026-11-29 (maintainer, /quest-plan):

- ✅ Rename before the `0.22.0` cut (rejected: renaming after the cut with a
  pointer release for each; holding the three back with `publish = false`,
  which breaks the published moq-tokio and moq-audio that depend on them).
  None of the three is on crates.io yet, and the cut first-publishes them by
  token, so renaming now costs one mechanical PR and saves three retired names.
- ✅ kuic and kongest stay in this repository (rejected: moving them to
  moq-dev/kodecs; a separate moq-dev/kuic). In the six months to 2026-11-29,
  131 of moq-quic's 213 commits also changed moq-net, moq-tokio, moq-uring, or
  moq-congestion, and the credit and pacing models span moq-quic and moq-net,
  so a split would turn most QUIC fixes into a release and a bump.
- ✅ The names (all free on crates.io as of 2026-11-29): `kuic`, `kongest`,
  `kopus`, following `kio` and `k264` (rejected: `kquic`).
- ✅ Only MoQ-branded packages share the `0.22.0` minor; the k-named crates
  keep their own version lines, as `kio`, `kio-macros`, and `qmux` already do
  (rejected: putting kuic and kongest on the shared minor). A generic crate's
  version should move with its own changes, not with MoQ's API cuts. Add
  `kuic` and `kongest` to `version.json`'s `exemptions.rust` and the list in
  [RELEASE.md#versions](/RELEASE.md#versions), and the cut's exempt-package
  registry check in [the cut](/quest/m3/release/cut.md); `kopus` is already
  covered by moq-opus-release-config's exemption, renamed below.

Approach: rename the directories (`rs/kuic`, `rs/kongest`, `rs/kopus`), the
package names, and every `moq_quic`, `moq_congestion`, and `moq_opus` path
across `rs/`, `bench/`, `test/`, `doc/`, `nix/`, `sh/`, `rs/workspace-hack`,
CI workflows, skills (`verify-credit` names `rs/moq-quic`), and quest files
(`rg -l 'moq[-_](quic|congestion|opus)'`). Keep each crate's current version
(`0.1.0`).

Release configuration to update in the same PR:

- [crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md) lists
  moq-quic, moq-congestion, and moq-opus among the crates the cut
  first-publishes; rename them there.
- [moq-opus-release-config](/quest/m2/moq-opus-release-config.md) adds
  `moq-opus` to `version.json`'s `exemptions.rust` and ships
  `rs/moq-opus/LICENSE` as `LICENSE-OPUS`. Whichever lands second renames
  what the first added; keep the `LICENSE-OPUS` artifact name, which names
  the license, not the crate.

Public API: breaking for anyone depending on these crates by path or git (the
crate names change); none for crates.io users, since none is published. The
moq-tokio, moq-uring, and moq-audio APIs don't change. Wire: none.

## Related

- [kodecs](/quest/m2/kodecs/README.md) - moves kopus to moq-dev/kodecs before the cut
