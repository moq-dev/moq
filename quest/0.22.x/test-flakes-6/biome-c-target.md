# [S] Biome stays out of generated Rust documentation during local CI

## Goal

A second full local CI run in the same checkout can lint while Rust regenerates
documentation without failing on a missing file under the C build directory.

## Plan

- The first full run for [the docs PR](https://github.com/moq-dev/moq/pull/11822)
  passed. On the next run Biome reported OS error 2 at
  `c/moq/build/odd/aarch64-unknown-linux-gnu/doc/kixel_net` during Rust checks.
  The directory existed afterward and the isolated Biome task passed unchanged.
- Reproduce with the target symlink left by `sh/c/check.sh`. Trace why Biome
  sees it despite `sh/js/biome.sh` passing only paths Git lists. Keep generated
  output outside the lint traversal and verify a genuine source violation still
  fails. Preserve the C check for a target directory named like a triple.
