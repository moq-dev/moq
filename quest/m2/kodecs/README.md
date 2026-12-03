# Reusable media crates live in moq-dev/kodecs

## Goal

moq-dev/kodecs holds and publishes on crates.io the media crates that are
useful without MoQ: `kodecs-opus` (Opus), `kodecs-vaapi` (VA-API),
`kodecs-nvenc` (NVENC), `kodecs-v4l` (Video4Linux), `kodecs-rtmp` (RTMP), and
`kodecs-h264` and `kodecs-h265` (H.264 and H.265 bitstream parsing). moq-video, moq-audio, moq-mux, and moq-rtmp depend on them by
crates.io version, nothing in this repository vendors their code anymore,
and each retired published name points at its replacement.

Non-goals: moving the QUIC stack (renamed in place to `kuic` and
`kongest`, and kept in this repository: decided 2026-11-30, maintainer,
since most kuic changes also change moq-tokio, moq-uring, or moq-relay),
moq-audio's DSP (echo cancellation,
resampling, time stretch), or moq-mux's container parsers (TS, MKV, FLV),
which are still too entangled with MoQ types to extract (in 2026-11, 122 of
moq-mux's 150 source files used MoQ crates). `moq-msf` keeps its name: MSF is
a MoQ format, and `msf` is taken on crates.io by an unrelated crate.

## Plan

Decided 2026-11-30 (maintainer, /quest-run,
[moq-dev/kodecs#9](https://github.com/moq-dev/kodecs/pull/9#issuecomment-7293235860)):
✅ each crate move's kodecs PR (k4l, kopus, nvenk, k264, ktmp, kaapi) lands by
admin merge with a merge commit, bypassing kodecs's squash merge queue, once
`just ci` passes on the PR's head, so the moved history survives (rejected:
switching the queue to merge commits for the move period; squashing, which
loses the history).

Decided 2026-12-01 (maintainer, /quest-run,
https://github.com/moq-dev/moq/pull/10054#issuecomment-7297615254): ✅ rename
every kodecs crate to `kodecs-<codec>` before it is published, then lift the
publish hold (rejected: keeping `kopus`'s published name; other naming
schemes). The new crates start at 0.1.0 under their new names. Each move still
lands by admin merge with a merge commit. The hold lifted on 2026-12-01
(below). The decisions below predate the
rename and keep the old names; each child quest keeps its file and branch name.

Decided 2026-12-01 (maintainer, /quest-run,
https://github.com/moq-dev/moq/pull/10050#issuecomment-7299794740): ✅ no
`kopus` pointer release: `kopus` was never published (crates.io has no
`kopus`), so Opus ships first as `kodecs-opus`. This supersedes the pointer
part of the rename decision above (rejected: publishing a `kopus`
placeholder to reserve the name).

| Old name | New name | Child |
|---|---|---|
| `k264` | `kodecs-h264` | done in [moq-dev/moq#10054](https://github.com/moq-dev/moq/pull/10054) |
| `k265` | `kodecs-h265` | done in [moq-dev/moq#10179](https://github.com/moq-dev/moq/pull/10179) |
| `nvenk` | `kodecs-nvenc` | done in [moq-dev/moq#10055](https://github.com/moq-dev/moq/pull/10055); `moq-nvenc` 0.1.3 points at it ([moq-dev/moq#10056](https://github.com/moq-dev/moq/pull/10056)) |
| `kaapi` | `kodecs-vaapi` | done in [moq-dev/moq#10406](https://github.com/moq-dev/moq/pull/10406); `moq-vaapi` 0.2.2 pointer pending ([kaapi](/quest/m2/kodecs/kaapi.md)) |
| `k4l` | `kodecs-v4l` | done in [moq-dev/moq#10052](https://github.com/moq-dev/moq/pull/10052); [`moq-v4l` 0.1.1](https://crates.io/crates/moq-v4l/0.1.1) points at it ([moq-dev/moq#10057](https://github.com/moq-dev/moq/pull/10057)) |
| `ktmp` | `kodecs-rtmp` | done in [moq-dev/moq#10053](https://github.com/moq-dev/moq/pull/10053) |
| `kopus` | `kodecs-opus` | [moq-dev/moq#10050](https://github.com/moq-dev/moq/pull/10050) |

Decided 2026-11-29 (maintainer, /quest-plan):

- ✅ Split into a separate repository, moq-dev/kodecs (rejected: generic
  names published from this repository, as `kio` is; renaming in-tree now and
  splitting later; Drop). This reverses, for these crates only, the
  2026-10-30 rule that moq vendors upstream code in-tree and
  [moq-dev/moq#8235](https://github.com/moq-dev/moq/pull/8235), which moved
  moq-vaapi in from moq-dev/vaapi because the separate repository made every
  fix a publish-then-bump round trip. The maintainer wants these crates
  visibly reusable outside MoQ under their own names, as k264 was.
- ✅ kodecs holds kopus, kaapi, nvenk, k4l, ktmp, k264, and k265 (rejected:
  the names kv4l and krtmp; leaving moq-v4l and the vendored rml_rtmp in this
  repository).
- ✅ This repository consumes kodecs by crates.io version (rejected: a git
  submodule with path dependencies, which complicates worktrees, Nix, and mbx;
  a Nix flake input, which breaks cargo users outside Nix). kodecs publishes
  on every landing, and an automated PR bumps this
  repository. A change
  spanning both repositories lands in kodecs first, then this repository
  bumps to the published version (the `rs/AGENTS.md` rule
  [no Cargo patches](/quest/m3/no-cargo-patch.md) adds).
- ✅ The existing kixelated/k264 repository (licenses and a README only)
  becomes kodecs.
- ✅ Everything here lands before the `0.22.0` cut, in m2 (rejected: names
  only before the cut, with the repo moves in m4; names plus k264/k265;
  keeping it all in m4). The 0.22 line then publishes and depends on the
  final crate names, and the cut never bumps `moq-vaapi`, `moq-nvenc`, or
  `moq-v4l` to `0.22.0` (none is exempt from the shared minor, so `just
  version` would). kopus moves now too, taking
  [opus-safe](https://github.com/moq-dev/kodecs/tree/main/quest/m1/opus-safe) with it.

Agent decisions:

- One child per moved crate, so each lands and publishes on its own. k264 and
  k265 go first, since they replace three duplicate parsers, and kaapi waits
  on them because its vendored cros-codecs parser is one of the three.
- Each moved crate keeps its git history (`git filter-repo` on its path) and
  restarts at `0.1.0` under its new name, `kodecs-opus` included (the
  2026-12-01 rename supersedes the earlier exception that kopus continue its
  own version line). Like `kio`, every
  kodecs crate keeps its own version line, off MoQ's shared minor
  (maintainer, 2026-11-29).
- Each move also drops its crate from this repository's release
  configuration: `release-rs.yml`'s crate list,
  [crates-trusted-publisher](/quest/m3/crates-trusted-publisher.md), and
  `version.json`.
- Decided 2026-12-01 (maintainer, /quest-import of
  [#10163](https://github.com/moq-dev/moq/issues/10163), from
  [moq-dev/kodecs#22](https://github.com/moq-dev/kodecs/pull/22#issuecomment-7318375578)):
  ✅ a new kodecs crate's first version (kodecs-h265 and kodecs-vaapi are
  next) is the maintainer's manual publish, never the `Release` workflow,
  and its trusted-publisher quest lives in kodecs, not here (rejected: a
  token first publish by `Release`, then a trusted publisher added by the
  move's quest; a `Maintainer (action):` wait in this repository). Trusted
  publishing can't create a crate, and kodecs's `release.yml` publishes only
  through OIDC once kodecs's `quest/m1/release-oidc.md` removes
  `CARGO_REGISTRY_TOKEN`. Steps:
  - The move's kodecs PR adds the crate with a `[[package]]` entry setting
    `release = false` in kodecs's `.release-plz.toml`, so `Release` skips it
    (Cargo.toml's `publish = false` would block the manual publish too).
  - After it lands, the maintainer publishes the first version by hand from
    the landed kodecs tree with a short-lived token, adds its crates.io
    trusted publisher (moq-dev/kodecs, workflow `release.yml`, environment
    `publish`), and removes the `release = false` entry so later versions go
    through `Release`. No agent publishes. kodecs's quest tree tracks these
    steps.
  - This repository's dependency bump waits for the publish, as a
    `moq-dev/kodecs:` wait on the move's moq PR checked with
    `cargo info <crate>`.
- Retired published names (`moq-vaapi`, `moq-nvenc`, `moq-v4l`) get a final
  pointer patch release whose README and description name the replacement,
  following [retired names](/quest/m3/release/retired-names.md): no yank. The
  pointer patch keeps the last working code and API unchanged, since Cargo
  picks it for every released `moq-video` that depends on the old name; only
  the README and package description change.
- Decided 2026-11-30 (maintainer, /quest-run): ✅ kodecs's merge queue uses
  `MERGE` only while the crate moves land, so each keeps the history it
  carries (rejected: `MERGE` for good; landing the moves squashed). The
  `main` ruleset (id 28369443) was switched through the API; dotfiles'
  `repo-settings` does not manage a queue's merge method, so nothing flags
  it until the restore below.
- Decided 2026-11-30 (maintainer, /quest-run): ✅ hold every kodecs publish
  by disabling kodecs's `Release` workflow while moves land (rejected:
  pausing the moves). Lifted 2026-12-01: kodecs-h264, kodecs-nvenc,
  kodecs-opus, kodecs-rtmp, and kodecs-v4l 0.1.0 are on crates.io, each with
  its trusted publisher for kodecs's `release.yml`.
- Each vendored crate's upstream check moves with it: its
  [vendor sync](/quest/m3/vendor-sync/README.md) child moves to kodecs's quest
  tree (or that tree's next run), and this repository's vendor sync drops it.

This README's own work, once every child has merged: confirm `rs/` vendors
none of these crates' code (`rg -l 'cros-codecs|unsafe-libopus|rml_rtmp|libv4l-rs|nvidia-video-codec-sdk' rs`),
that [the vendor sync](/quest/m3/vendor-sync/README.md) lists kodecs's
crates as out of scope, and that kodecs's `main` ruleset's merge queue is back
to `SQUASH` (`gh api repos/moq-dev/kodecs/rulesets/28369443 --jq
'.rules[] | select(.type == "merge_queue") | .parameters.merge_method'`).

## Closes

- [#10163](https://github.com/moq-dev/moq/issues/10163)

## Related

- [Vendor sync](/quest/m3/vendor-sync/README.md) - its vaapi, nvenc, v4l, and rml children move to kodecs
- [GPU CI](/quest/m3/gpu-ci.md) - the NVENC tests it gates move with kodecs-nvenc
- [SRT handshake panics](/quest/m1/srt-handshake-panics.md) - adds `kodecs-srt` to kodecs, a new crate on the manual first publish
