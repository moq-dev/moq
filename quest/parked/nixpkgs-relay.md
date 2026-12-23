# [S] Document moq-relay in nixpkgs

## Goal

Ship the released relay in nixpkgs with kixelated as maintainer and
nixpkgs-update tracking `moq-relay-v*` tags. Once it reaches nixpkgs-unstable,
document `nix-shell -p moq-relay` and `pkgs.moq-relay` in `doc/setup/install.md`
beside the existing flake commands.

Keep the flake, overlay and nix.moq.dev cache for `main` and `release` builds.
The NixOS service module, moq-gst and moq-bench stay out of scope.

## Plan

Decided 2026-11-05 and 2026-11-29 (maintainer): prepare the relay alone
after the 0.22.0 cut. The maintainer reviews and submits the nixpkgs PR.
The [CLI package](/quest/parked/nixpkgs-cli.md) follows separately.

Decided 2026-12-14 (afk, /quest-afk): package 0.22.3 with nixpkgs'
`rust-jemalloc-sys-unprefixed` so fortify stays enabled. Use `gitUpdater`
to select stable `moq-relay-v*` tags and `nix-update-script` to refresh
`cargoHash`. The releases API selected 0.22.2 even though 0.22.3 was tagged.

After the waits clear, verify the install command against nixpkgs-unstable,
update the install guide and delete this quest.

## Waiting

- Maintainer: review both commits on [kixelated/nixpkgs:moq-relay](https://github.com/kixelated/nixpkgs/tree/moq-relay)
  and open the PR against NixOS/nixpkgs master in your own words. Keep both
  `Assisted-by:` trailers. The [nixpkgs AI policy](https://github.com/NixOS/nixpkgs/blob/master/CONTRIBUTING.md#automationai-policy)
  requires a responsible human to review the contribution before submission.
  Record the upstream PR link here.
- NixOS/nixpkgs: merge the maintainer entry and relay package. Verify that
  the upstream PR is merged and master has `pkgs/by-name/mo/moq-relay/package.nix`.
- NixOS/nixpkgs: publish the package to nixpkgs-unstable. Verify with
  `nix run github:NixOS/nixpkgs/nixpkgs-unstable#moq-relay -- --help`.

## Closes

- [#10156](https://github.com/moq-dev/moq/issues/10156)

## Related

- [moq-cli in nixpkgs](/quest/parked/nixpkgs-cli.md) - the CLI follows once its release feature set lands
