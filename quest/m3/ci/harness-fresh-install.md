# [XS] The test harness runs in a fresh worktree

## Goal

`just test harness` passes in a fresh worktree with no `node_modules`.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Today it fails in `test/interop/staging.test.py` (the wire-compat check): `sh/js/install.py`
writes `node_modules/.moq-install` before `node_modules` exists. Installing the JS
dependencies first hides it. Make the installer create the directory (or write its marker
only after the install created it), and confirm with a fresh `git worktree add`.
