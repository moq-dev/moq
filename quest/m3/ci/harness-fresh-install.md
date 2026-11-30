# [XS] The test harness runs in a fresh worktree

## Goal

`just test harness` passes in a fresh worktree with no `node_modules`.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Today it fails in `test/interop/staging.test.py` (the wire-compat check): the staging
fixture's `bun` stub handles only `resolve.ts resolve` and returns success for the install
without creating `node_modules`, so `sh/js/install.py` then writes `node_modules/.moq-install`
into a directory that doesn't exist. Installing the JS dependencies first hides it. The real
installer already writes its stamp only after a successful install, so leave it alone: stub the
install step at the staging boundary instead (creating the directory in the installer would let
the fixture stamp a real checkout as installed without installing). Confirm from a fresh
`git worktree add`.
