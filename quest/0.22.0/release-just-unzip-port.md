# [S] Port Windows just-action fix to release and reship failed binary/FFI releases

## Goal

`release` carries [moq-dev/moq#11514](https://github.com/moq-dev/moq/pull/11514) (`taiki-e/install-action` `v2.91.1` in `.github/actions/just/action.yml`) so Windows release builds no longer fail with `unzip: command not found`, replacement patch releases of `libmoq`, `moq-relay`, `moq-cli`, and `moq-ffi` publish complete Windows and FFI channel artifacts, and this quest is deleted on `main` once shipped.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11631](https://github.com/moq-dev/moq/issues/11631), [moq-dev/moq#11632](https://github.com/moq-dev/moq/issues/11632), [moq-dev/moq#11633](https://github.com/moq-dev/moq/issues/11633), and [moq-dev/moq#11635](https://github.com/moq-dev/moq/issues/11635)):
- ✅ Backport `#11514` to `release` and ship replacement patch releases for `libmoq`, `moq-relay`, `moq-cli`, and `moq-ffi` so every channel has Windows artifacts (rejected: backport only without re-shipping failed tags; waiting for the next cut from `main`).

Context:

- Culprit: [moq-dev/moq#11379](https://github.com/moq-dev/moq/pull/11379) pinned `taiki-e/install-action` `v2.90.8`, which requires `unzip` on Windows hosted runners (`unzip: command not found`). `main` fixed it in [moq-dev/moq#11514](https://github.com/moq-dev/moq/pull/11514) (`5bc2ac0026`), but `release` still carries `v2.90.8`, failing `libmoq-v0.22.4` (run `49202632817`), `moq-relay-v0.22.3` (run `49203149759`), `moq-cli-v0.22.4` (run `49203861068`), and `moq-ffi-v0.22.4` (run `49204085235`, where only Swift published and Dart/Go/Kotlin/C++ Windows artifacts failed).

Decided 2026-12-13 (afk, /quest-afk): Restore the published baseline from the failed tag's successful Linux build and request explicit patch versions. This keeps the API check intact and gives unchanged crates new tags.

1. Before the backport, check the latest releases selected by `sh/api-diff/ffi.sh`. If `moq-ffi-v0.22.4` still lacks its Linux archive (`moq-ffi-default-0.22.4-x86_64-unknown-linux-gnu.tar.gz`, containing `lib/libmoq_ffi.so`), recover `moq-ffi-default-0.22.4-x86_64-unknown-linux-gnu.tar.gz` and its `.sha256` sidecar from [run 49204085235](https://github.com/moq-dev/moq/actions/runs/49204085235)'s `cpp-native-x86_64-unknown-linux-gnu` artifact. Verify the run SHA against the tag, the downloaded artifact against its Actions digest, and the tarball against its `.sha256` sidecar. With maintainer approval, attach both files to `moq-ffi-v0.22.4`, preserving existing assets. Confirm `sh/api-diff/ffi.sh` can download and extract both the FFI archive (`lib/libmoq_ffi.so`) and the latest published `libmoq` Linux archive.
2. Cherry-pick `5bc2ac0026` onto `release` in a backport PR. Follow [RELEASE.md](/RELEASE.md) for both PRs, including local `just gate`, `just api-diff --deny` and the release merge queue.
3. After the backport lands, open a patch PR against `release`. The action change alone misses `release-rs.yml`'s path filter. Use `release-plz set-version` with one `crate@version` argument per affected crate (`libmoq`, `moq-relay`, `moq-cli`, `moq-ffi`), choosing each next unpublished patch independently. Disable changelog rewrites as in `sh/version.py`, record the packaging fix in each changelog, update lockfiles and regenerate with `just rs cargo-nix`.
4. Verify the merged manifest changes trigger `release-rs.yml` on `release` and `just rs release` publishes all four crates and pushes their new tags. Check every platform's binary archives, including Windows zips, and each FFI package on its publication channel.
5. Once the backport and replacement releases succeed, delete this quest in a deletion-only PR into `main`.

Public API: none. Wire: none.

## Closes

- [#11631](https://github.com/moq-dev/moq/issues/11631)
- [#11632](https://github.com/moq-dev/moq/issues/11632)
- [#11633](https://github.com/moq-dev/moq/issues/11633)
- [#11635](https://github.com/moq-dev/moq/issues/11635)
