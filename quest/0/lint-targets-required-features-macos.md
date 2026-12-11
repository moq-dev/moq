# [XS] Fix just check's explicit lint-targets on macOS for examples with required features

## Goal

`just check` passes `check rs` on macOS when the whole workspace is selected (such as for a `Cargo.lock` change), instead of failing in `just rs lint-targets` with ``error: target `fuzz-seeds` in package `moq-uring` requires the features: `fuzz` ``, with a check that the bench and example lint step runs every selected target that has required features.

## Plan

Culprit PR: [moq-dev/moq#11259](https://github.com/moq-dev/moq/pull/11259) (`3e7b3b10b3`), which added `lint_target_args` in `sh/rs/select.sh` and the `lint-targets` recipe in `rs/justfile`. Found on [moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978), whose `Cargo.lock` change selects the workspace.

- Reproduce on macOS (mini) from a checkout of `main`. The args `lint_target_args ""` prints under `packages=ALL` include `--package <moq-uring id> --example fuzz-seeds` and `--features ... moq-uring/fuzz ...`, yet `cargo check --locked` with them still refuses `fuzz-seeds`. Find why Cargo doesn't apply `moq-uring/fuzz` there (for example, a package Cargo resolves differently on macOS, or how a pkgid URL in `--package` meets a `name/feature` spec), and fix the selection at its cause rather than by dropping the example.
- Check whether Linux, where the merge queue passed #11259, hits the same error when the workspace is selected.

Public API: none. Wire: none.
