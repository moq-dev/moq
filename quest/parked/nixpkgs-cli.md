# [S] moq-cli in nixpkgs

## Goal

`nix-shell -p moq-cli` installs the released `moq` binary from upstream
nixpkgs with `moq-cli`'s default feature set (capture, play, and the hardware
encoders), kept current by nixpkgs-update from our `moq-cli-v*` tags.
`doc/setup/install.md` gives the command once it reaches nixpkgs-unstable.

## Plan

Decided 2026-11-05 (maintainer, /quest-plan):

- Should the nixpkgs moq-cli wait for cli-packaging?
  - Don't wait
  - ✅ Wait for cli-packaging
- The maintainer added "moq-cli only when we're happy with the feature set"
  and left the bar to the planner. Decided: the bar is
  [Ship capture and playback](/quest/parked/cli-packaging.md) merged, since that
  is when every distribution builds `moq-cli`'s default feature set with
  capture and play enabled (decided 2026-12-07: no separate `full` feature).

Follow [moq-relay in nixpkgs](/quest/parked/nixpkgs-relay.md)'s process: prepare
a branch on kixelated/nixpkgs with `Assisted-by:` trailers, then wait for the
maintainer to review and open the PR. The maintainer-list entry already exists
by then.

The attribute is `moq-cli`, because nixpkgs' `moq` is an unrelated Go mocking
tool ([matryer/moq](https://github.com/matryer/moq)) that also installs
`bin/moq`. Set `meta.mainProgram = "moq"`. Build with `moq-cli`'s default
features plus the `jemalloc` feature our overlay uses (`--features jemalloc`).
`vaapi` and `nvidia` dlopen
their driver libraries, so make them findable at runtime (for example
`addDriverRunpath` for libcuda, and libva on the runpath). Prove it with
`moq devices` and `moq play` on a NixOS host, not only `--help`.

## Required

- [Ship capture and playback](/quest/parked/cli-packaging.md) - turns capture and play on in `moq-cli`'s default feature set that the nixpkgs package builds
- [moq-relay in nixpkgs](/quest/parked/nixpkgs-relay.md) - kixelated's maintainer entry and the package conventions
