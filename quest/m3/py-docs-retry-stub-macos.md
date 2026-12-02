# [XS] The Python API reference builds on macOS

## Goal

The Sphinx build of `py/moq-rs/docs` (`doc/lib/py/build-api.sh`, run by the
doc site and `just py docs`) passes on a macOS host, where today it fails
with the `moq.retry` stub not found, and the next stub pair whose names
differ only by case fails on Linux too instead of only on a case-insensitive
filesystem.

## Plan

One of the macOS-only failures collected in
[#10146](https://github.com/moq-dev/moq/issues/10146); kept as a quest by the
maintainer in its `/quest-import` (2026-12-01).

`moq` exports both `retry` (a function) and `Retry` (an enum), and
`py/moq-rs/docs/index.md`'s autosummary lists both, so their generated stubs
`moq.retry.rst` and `moq.Retry.rst` are one file on case-insensitive APFS.
`conf.py`'s `autosummary_filename_map` already gives `moq.media.catalog` its
own stub name for the same clash with `moq.media.Catalog`.

- Map `moq.retry` to `moq.retry-function` beside it.
- This is the second such pair, so make the build find the next one on
  Linux: in `conf.py`, fail when two autosummary names fold to the same stub
  file name after `autosummary_filename_map` applies, naming both.
- Verify on a macOS host that the build passes, and on Linux that removing
  the new map entry fails the build.

## Hosts

- macos - the clash needs a case-insensitive filesystem
