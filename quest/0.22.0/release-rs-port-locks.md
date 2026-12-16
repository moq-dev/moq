# [XS] Backport standalone lockfile syncing to Release RS

## Goal

Keep standalone Cargo.lock files current on release-plz PRs against `release` so locked builds pass without manual commits.

## Plan

Backport [the main workflow fix](https://github.com/moq-dev/moq/pull/11799) and its version script and test through a PR targeting `release`. Keep the Nix plan and hash paths used on that branch (including `nix/Cargo.nix` before the next cut). Verify a lockfile-only change is committed and a second run is clean. If a cut already brought the fix over, verify it there instead.

Remove this quest on `main` once the workflow on `release` includes the fix.
