# [XS] macOS workspace-install overlap test cannot stall at its FIFO handoff

## Goal

`sh/js/install.test.py::Install.test_overlap` passes reliably on macOS without hanging at its parent-to-child handoff, while preserving the assertion that overlapping workspace installers run Bun once.

## Plan

Imported 2026-12-02 from [moq-dev/moq#10415](https://github.com/moq-dev/moq/issues/10415) (child of `test-flakes-5` per the repository flake rule).

During macOS `just ci` on [moq-dev/moq#10378](https://github.com/moq-dev/moq/pull/10378), `Install.test_overlap` stalled for over 12 minutes at `recipe.wait()` (`sh/js/install.test.py:78`) after opening and closing the `continue` FIFO for writing with no payload (`with (root / "continue").open("w"): pass`), while the fake `bun` still held the FIFO open for reading and `.tmp/bun-install.lock` blocked the second installer.

Guidance:

- Replace the empty-EOF FIFO handoff in `sh/js/install.test.py` with an explicit byte (or a parent-owned pipe / `stdin` write) and make the fake `bun` wait for that byte (`f.read(1)` or `readline()` instead of `f.read()` at lines 47-48, which returns only at EOF), so the byte itself is the signal and a lost or delayed EOF on macOS cannot stall it.
- Keep `recipe.wait(timeout=...)` bounded only as a safety failure diagnostic if appropriate, never as a retry or sleep workaround, and verify the overlap assertion still fails when locking is disabled.

Public API: none. Wire: none.

## Hosts

- macos - the stall occurred on macOS FIFO EOF handoff

## Closes

- [#10415](https://github.com/moq-dev/moq/issues/10415)
