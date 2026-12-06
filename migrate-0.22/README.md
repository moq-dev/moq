# 0.22 migration ledger

The landed-so-far pass of the [migration
audit](/quest/m3/release/migrate-audit.md) for the `0.22.0` cut. `MIGRATE.md`
files change only at the cut (`sh/migrate.sh`), so the audit's corrections and
missing notes wait here, per package, for the cut to write into each guide's
transition section. The cut deletes this directory.

Audited through `18ec1af051`: every PR merged to `main` since the `release`
merge base `d0b086e71b` whose title has `!` (608) or whose Impact section has
a migration or breaking note (153 candidates), checked against each guide's
`## Unreleased`, each PR's Impact section, the `origin/release` source, and
`just api-diff` against the published versions. Breaks merged later belong to
the delta pass.

Each package section has:

- **Corrections to `## Unreleased`**: entries to replace or drop, mostly API
  no release had, history a later PR reversed, or names a later PR changed.
- **Missing notes**: paste-ready notes for breaks no guide covers, including
  those whose note lives only in a PR's Impact section.
- **Auto-trait changes**: `Send`, `Sync`, and unwind-safety losses and what to
  do about each.
- **Disposition**: every break touching the package, once: covered by
  `## Unreleased`, by a missing note, by its PR's Impact text, or needing no
  note and why.

| File | Packages |
| --- | --- |
| [net.md](net.md) | moq-net, retired moq-pattern |
| [js-net-wire.md](js-net-wire.md) | `@moq/net`, `@moq/clock`, retired `@moq/pattern`, published wire versions |
| [ffi-python-kotlin.md](ffi-python-kotlin.md) | moq-ffi, Python, Kotlin |
| [swift-go-dart.md](swift-go-dart.md) | Swift, Go, Dart |
| [c-cpp-obs.md](c-cpp-obs.md) | libmoq, moq-c, C++, OBS |
| [formats.md](formats.md) | moq-mux, hang, LOC, MSF, JSON, moq-archive, retired flate and binary, hang catalog |
| [relay-cli-gateways.md](relay-cli-gateways.md) | moq-relay, moq-cli, moq-gst, NixOS module, RTMP, HLS, SRT, RTSP, WebRTC |
| [runtime-auth-stats.md](runtime-auth-stats.md) | kio, moq-tokio, moq-uring, kuic-sock (was moq-sock), qmux, moq-auth, moq-stats, and their JS counterparts |
| [media-apps.md](media-apps.md) | moq-audio, moq-video, moq-transcode, GPU crates, `@moq/signals`, `@moq/watch`, `@moq/publish`, `@moq/room`, retired Rust moq-room and MoQ Boy |

Breaks touching no published package need no note: planning-only PRs, the
CARLA demo ([#8011](https://github.com/moq-dev/moq/pull/8011),
[#8937](https://github.com/moq-dev/moq/pull/8937)), the unpublished
`moq-bench` ([#5597](https://github.com/moq-dev/moq/pull/5597)), and the private
`@moq/e2ee` ([#6920](https://github.com/moq-dev/moq/pull/6920)).

moq-e2ee stays on its own experimental 0.0.x line, so the cut writes no
section for it: [its guide](/rs/moq-e2ee/MIGRATE.md) says how to move from
crates.io's 0.0.26 to the finished `moq-e2ee-01` format. Its line saying
`track::Producer::abort` and `datagram::Producer::abort` take a `moq_net::Error`
is stale since [#10616](https://github.com/moq-dev/moq/pull/10616) deleted both:
the cut replaces it with "drop the producer to stop a track unfinished".

The maintainer decided this pass's open questions on 2026-12-01; each file's `## Decisions` and the audit quest's Plan record them. No
code block here was compiled; the cut's compile check covers them.

## Top-level release notes

Stubs for the cut's top-level release notes; the maintainer writes the copy.

- Fixed before the cut: first-party `moq_mux::Source` holders (moq-hls, `moq play`, `moq export`, `moq fetch`, WHEP, outbound WHIP, RTMP, moq-ffi) follow a cold on-demand claim onto its job; new `Binding::{open, subscribe, poll_closed}`, `binding::Open`, and `Source::{pinned, settle, closed}` ([#10521](https://github.com/moq-dev/moq/issues/10521)).
