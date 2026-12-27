# [S] Ship LICENSE-APACHE and LICENSE-MIT in published Rust crates and npm packages

## Goal

Include `LICENSE-APACHE` and `LICENSE-MIT` in every published MIT/Apache-2.0 Rust `.crate` tarball and `@moq/*` npm package, enforce their presence in `sh/rs/verify-packages.py` and the JS packaging check so new packages cannot omit them, and add a top-level `permissions: {}` to `.github/workflows/docker.yml`.

## Plan

Verified on `origin/main` from [#14338](https://github.com/moq-dev/moq/issues/14338):
- **Rust**: 32 workspace crates are publishable (`publish != []`). Only `rs/kuic`, `rs/kuic-sock`, and `rs/kongest` carry crate-local `LICENSE-APACHE` and `LICENSE-MIT` as regular checked-in files (not symlinks; their `LICENSE-MIT` preserves Quinn's copyright notice). The other 29 publishable crates (`hang`, `kio`, `kio-macros`, `kixel-net`, `libmoq`, `moq-*`, `qmux`) lack both files and ship no license files in their `.crate` tarballs (`rs/kio/Cargo.toml:15` already includes `"/LICENSE-*"` in `include`, so adding the files is sufficient there).
- **npm**: All 11 publishable `(MIT OR Apache-2.0)` packages (`@moq/{auth,clock,hang,json,msf,net,publish,qmux,room,signals,watch}`) package `dist/` via `js/common/package.ts:132-137`, which copies `README.md` and `/^[A-Z0-9]+-(LICENSE|PATENTS)$/` notices but omits the root `LICENSE-APACHE` and `LICENSE-MIT`. (`@moq/libav` is `LGPL-2.1-or-later` and builds via `js/libav/package.nix`.)
- **Docker workflow**: `.github/workflows/docker.yml:1-35` has job-level `permissions` blocks but no top-level `permissions: {}`.

Approach:
1. **Add crate-local license files to the 29 publishable Rust crates**:
   - Copy the repository root's `LICENSE-APACHE` and `LICENSE-MIT` as regular checked-in files into each of the 29 publishable crates lacking them, matching the mechanism already used by `rs/kuic/`, `rs/kuic-sock/`, and `rs/kongest/` (regular files work across Linux, macOS, and Windows checkouts without symlink issues or per-crate `Cargo.toml` `include` overrides). Leave `rs/kuic/`, `rs/kuic-sock/`, and `rs/kongest/` untouched.
2. **Enforce Rust license files on both `main` and `release` (`sh/rs/verify-packages.py:55-74`, `sh/rs/verify-packages.test.py`, and `main`'s merge queue)**:
   - Because `sh/rs/verify-packages.py` runs only in `.github/workflows/release-rs.yml:76` (on pushes to `release`), add a workspace-level check that runs in `main`'s merge queue (e.g. a real-workspace test in `tooling-tree` via `sh/rs/verify-packages.test.py` or a dedicated check in `sh/dispatch.d/rust.sh` selected when `rs/**/Cargo.toml` or `LICENSE-*` changes) verifying every publishable MIT/Apache-2.0 workspace crate carries both `LICENSE-APACHE` and `LICENSE-MIT` and that Cargo's package file list does not exclude them. This prevents a new crate without licenses from landing on `main`.
   - In `sh/rs/verify-packages.py`, also verify that every `.crate` tarball built by `cargo package` (and every publishable workspace crate) includes the required license files before publishing on `release`, and add unit tests in `sh/rs/verify-packages.test.py` covering missing and present license files (updating existing fixture crates to include them).
3. **Copy and enforce root license files in `@moq/*` npm packages (`js/common/package.ts:132-137`, `js/common/package.test.ts`, `sh/js/workspace.py`)**:
   - In `js/common/package.ts:132-137`, copy the repository root's `LICENSE-APACHE` and `LICENSE-MIT` into `dist/` alongside `README.md` (failing loud if either source file is missing; `package.ts:140-155`'s stamp digest already hashes every file in `dist/`).
   - Add an npm-side check (in `sh/js/workspace.py`'s `check_dist` and/or `js/common/package.ts`, plus unit coverage in `js/common/package.test.ts`) asserting every publishable `(MIT OR Apache-2.0)` package's `dist/` contains both `LICENSE-APACHE` and `LICENSE-MIT`, leaving non-MIT/Apache packages like `LGPL-2.1-or-later` `@moq/libav` unaffected.
4. **Narrow `.github/workflows/docker.yml` permissions (`.github/workflows/docker.yml:1-35`)**:
   - Add top-level `permissions: {}` to `.github/workflows/docker.yml`. Verify `just gh check` and `sh/gh/workflow-security.test.ts` pass.

Dropped during triage of [#14338](https://github.com/moq-dev/moq/issues/14338):
- `kongest` BSD-3-Clause notice (item 1b): false claim; `rs/kongest/src/gcc/LICENSE` (WebRTC BSD-3-Clause) and `rs/kongest/src/gcc/PATENTS` already exist and ship in the crate.
- `#[non_exhaustive]` on `kixel_net::goaway::Error` and `kuic::limits::Rate` (item 4): already rejected in [#14371](https://github.com/moq-dev/moq/pull/14371) (`da30627310`, which dropped `quest/0.23/rust-non-exhaustive-freeze.md`).
- `actions/attest` in `.github/workflows/release-rs.yml:78-145` and `provenance: mode=max` / `sbom` in `.github/workflows/docker.yml` (item 3): widens release workflow permissions for little gain over crates.io OIDC trusted publishing and BuildKit's default provenance.

Public API / wire: none.

## Closes

- [#14338](https://github.com/moq-dev/moq/issues/14338)
