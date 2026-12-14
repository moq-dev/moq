# [XS] Use --manifest-path in qmux bench docs instead of qmux@0.8.0

## Goal

Replace the version-pinned `-p qmux@0.8.0` package selector in `bench/README.md` and `rs/qmux/examples/bench.rs` with `--manifest-path rs/qmux/Cargo.toml` so the documented benchmark commands keep working across `qmux` crate version bumps.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11140](https://github.com/moq-dev/moq/issues/11140). Placed in `0.22.x-later` as Wave 2 patch-safe doc hygiene.

Verified state on `main`:
- Repo-wide `git grep` finds exactly four versioned `-p <pkg>@<ver>` selectors: `bench/README.md:203-205` and `rs/qmux/examples/bench.rs:15`, all pinning `-p qmux@0.8.0`.
- The version pin was added because `rs/qmux/Cargo.toml:48` dev-depends on `qmux06 = { package = "qmux", version = "0.6.3" }`, making bare `-p qmux` ambiguous; as soon as `release-plz` bumps `qmux` past `0.8.0` (e.g. `0.8.1` in [moq-dev/moq#11024](https://github.com/moq-dev/moq/pull/11024)), Cargo rejects `-p qmux@0.8.0`.
- `bench/README.md:217` (`cargo bench --locked --manifest-path rs/qmux/Cargo.toml --bench receive`) and `rs/qmux/README.md:21` already use `--manifest-path rs/qmux/Cargo.toml` cleanly without version pins.

Implementation guidance:
- Replace `-p qmux@0.8.0` with `--manifest-path rs/qmux/Cargo.toml` at `bench/README.md:203-205` and `rs/qmux/examples/bench.rs:15`.
- Verify the updated `cargo build --manifest-path rs/qmux/Cargo.toml --example bench` command builds cleanly.

Public API: none. Wire: none.

## Closes

- [#11140](https://github.com/moq-dev/moq/issues/11140)
