# [S] Run the coverage-guided fuzzers from the dev shell

## Goal

`just rs fuzz <target>` runs inside `nix develop` with nothing installed
outside the flake. Today `sh/rs/fuzz.sh` needs `cargo-fuzz` on `PATH` and a
rustup `nightly` toolchain, and the flake provides neither, so on a host with
only Nix a coverage-guided run stops before it builds. Round 1 of
https://github.com/moq-dev/moq/pull/11395 hit this and fell back to a seeded
random search of the `kuic-failover` mode.

## Plan

- Add `cargo-fuzz` to the default dev shell. `nix shell nixpkgs#cargo-fuzz`
  gets past the script's first check today.
- When rustup has no `nightly`, have `sh/rs/fuzz.sh` build with the flake's
  pinned `.#rust-nightly`, found the way `sh/rs/send-depth.sh` finds it
  (`nix build --no-link --print-out-paths`, its `bin` first on `PATH`). Keep
  rustup's nightly when it is present, so Nightly's fuzz job
  (`.github/workflows/nightly.yml`) builds as it does now. If the pin's
  `minimal` profile lacks what `-Zsanitizer=address` needs on x86_64 or
  aarch64 Linux, add it to the pin.
- Verify on a host without rustup's nightly:
  `nix develop -c just rs fuzz connection -- -max_total_time=60` builds and
  runs.
