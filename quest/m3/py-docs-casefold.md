# [XS] The Python API reference builds on a case-insensitive volume

## Goal

`doc/lib/py/build-api.sh` (run by `moq-doc:build`, so by `just check` whenever a
JS change selects every package) passes on a case-insensitive macOS volume.

## Plan

`moq` exports both the class `Retry` and the function `retry`
(`py/moq-rs/moq/__init__.py`), so Sphinx autosummary writes `moq.Retry.md` and
`moq.retry.md`, which collide on a case-insensitive volume. The build then
fails under `-W` with `autosummary: stub file not found 'moq.retry'`. Seen on
[moq-dev/moq#10175](https://github.com/moq-dev/moq/pull/10175) at `main`
`334e78e31b`. Fix it in the docs config, such as autosummary's
`autosummary_filename_map` for one of the two names, rather than renaming the
public API.

Also one of the macOS-only failures collected in
[moq-dev/moq#10146](https://github.com/moq-dev/moq/issues/10146) (kept by its
`/quest-import`, 2026-12-01). `conf.py` already maps `moq.media.catalog` for
the same clash with `moq.media.Catalog`, so this is the second pair: also make
the build fail on Linux when two autosummary names fold to the same stub file
name after `autosummary_filename_map` applies, naming both, and check on Linux
that removing the new map entry fails the build.

## Hosts

- macos - only a case-insensitive volume reproduces it
