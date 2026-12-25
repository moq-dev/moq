# [S] Move root pyproject.toml and uv.lock into sdk/py/

## Goal

Remove `pyproject.toml` and `uv.lock` from the repository root by moving the Python workspace manifest and lockfile into `sdk/py/` once `kixel-ai/rattle2` `snek ffi` v2 removes the `[tool.maturin]` root sdist backend.

Non-goals: changing Python package names (`moq-ffi`, `moq-rs`), public Python APIs, or PyPI publishing workflows.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ move root `pyproject.toml` and `uv.lock` into `sdk/py/` once the FFI generator switch removes `maturin` from root `pyproject.toml` (rejected: keeping `pyproject.toml` at repo root permanently).

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/ffi-exporter.md` and gate exporter-dependent packaging changes behind `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`) (rejected: keeping `rust2`'s `ffi-exporter`).

Today `pyproject.toml` lives at the repository root primarily so `maturin` can package `rs/**/*` into a source distribution alongside `py/moq-ffi`. Once `snek ffi` v2 replaces UniFFI/`maturin` and deletes `[tool.maturin]`, Python no longer needs a root manifest.

Steps:

- Move root `pyproject.toml` and `uv.lock` into `sdk/py/pyproject.toml` and `sdk/py/uv.lock` (moving Ruff repo-wide formatting config to `ruff.toml` or keeping `[tool.ruff]` explicit for repo Python scripts).
- Update `uv` invocations in `rs/xtask`, `sdk/justfile`, `quest.toml` / `sh/`, and `.github/workflows/` to pass `--project sdk/py` (or run from `sdk/py`).
- Verify `just sdk check --lang py`, `ruff check`, and `just ci`.

Public API: none. Wire: none.

## Required

- [Collapse language bindings under sdk/ with a shared sdk/manifest.toml](/quest/0.24/repo-layout/sdk-directory-and-manifest.md) - creates `sdk/py/`
- [Migrate moq-ffi off UniFFI to rattle2 snek ffi v2](/quest/parked/snek-ffi-v2.md) - removes `[tool.maturin]` from root `pyproject.toml`
