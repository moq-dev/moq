# [M] Cached cross-target Rust builds load the host proc macros they were built against

## Goal

`just ci`'s macOS and Windows cross-lint (`rs_cross`) never fails after an
mbx cache hit because rustc rejects a host proc macro, as in
`E0463: can't find crate for serde` when the restored `serde` metadata expects
another `serde_derive` hash. A restored target artifact always pairs with the
host proc macro the same build uses, and valid hits keep hitting. The cache is
never disabled or bypassed for these targets permanently.

## Plan

[The local fix](https://github.com/moq-dev/moq/pull/12476) trims host build
paths in cross-lint. Keep that workaround until mbx handles rebuilt macros
across Cargo homes. Once fixed upstream, bump mbx through kixel-ai/quest's
nixpkgs and this repo's quest input. Remove the workaround and run
`sh/rs/cross-cache.sh` on Linux. Verify that both target serde actions hit,
the evicted macro rebuilds and fresh rustc loads both cached copies.
Run `sh/rs/macos-cache-test.sh` on Apple Silicon before removing the native
remap in the dev shell and Rust cache action with the same upstream fix.

### Bug report draft

**Cached serde metadata rejects a rebuilt serde_derive across Cargo homes**

We were linting macOS and Windows targets from Linux on a docs-only change
with the mbx Cargo shim and a Nix Rust toolchain.

We ran `just ci` in moq-dev/moq. To isolate the issue, populate a private
cache with `cargo clippy --locked --target aarch64-apple-darwin --target x86_64-pc-windows-msvc --package moq-msf --lib`,
evict only the host serde_derive action and repeat with a fresh target
directory and another CARGO_HOME. Compile `extern crate serde;` against the
restored target metadata with both dependency directories on the search path.

rustc reported E0463, can't find crate for serde. Its metadata locator rejected
the host macro hash. The macro's mbx action key stayed the same across Cargo
homes but rebuilding it changed the hash expected by cached dependents.
Evicting both target serde files cleared the failure. Trimming build dependency
paths also worked with both target hits intact. Can mbx keep those hits while
ensuring a rebuilt macro has the expected hash?
[Original failure](https://github.com/moq-dev/moq/issues/12126)

Native aarch64 macOS also reproduces this on Rust 1.98.1 and mbx 2.2.0.
Build the registry copy of uniffi 0.32.2, evict only uniffi_macros, then
change Cargo home and target directory. The rebuilt macro keeps its action
key but rustc rejects its hash when loading the cached uniffi rlib. With
the original Cargo home and a fresh target it loads. Remapping the physical
Cargo home to /cargo also works with the macro miss and uniffi hit intact.
[Native failure](https://github.com/moq-dev/moq/issues/12508)

Original host: aarch64 Linux, Rust 1.98.1, mbx 2.1.0.

Append the [required disclosure](https://github.com/jdx/mr-boxington/blob/main/AGENTS.md#ai-disclosure)
for Codex (openai/gpt-6.3-astra, version unavailable), then the signature below.

(Written by GPT 6.3 Astra with medium effort)

## Waiting

- Maintainer (action): Review and post the `### Bug report draft` above at this [bug report](https://github.com/jdx/mr-boxington/discussions/new?category=troubleshooting-and-bug-reports), link the discussion here, and wait for an upstream fix before removing the workaround.

## Hosts

- linux - the cross-lint runs from Linux

## Closes

- [#12126](https://github.com/moq-dev/moq/issues/12126)
