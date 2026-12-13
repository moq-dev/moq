# [S] Move root pyproject.toml and uv.lock into sdk/py/

## Goal

Remove `pyproject.toml` and `uv.lock` from the repository root by moving the Python workspace manifest and lockfile into `sdk/py/` once `ffi-exporter` removes the `[tool.maturin]` root sdist backend.

Non-goals: changing Python package names (`moq-ffi`, `moq-rs`), public Python APIs, or PyPI publishing workflows.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ move root `pyproject.toml` and `uv.lock` into `sdk/py/` once `ffi-exporter` removes `maturin` from root `pyproject.toml` (rejected: keeping `pyproject.toml` at repo root permanently).

Today `pyproject.toml` lives at the repository root primarily so `maturin` can package `rs/**/*` into a source distribution alongside `py/moq-ffi`. Once `ffi-exporter` switches Python wheels to `rust2-ffi` (which ships wheels with no sdist and deletes `[tool.maturin]`), Python no longer needs a root manifest.

Steps:

- Move root `pyproject.toml` and `uv.lock` into `sdk/py/pyproject.toml` and `sdk/py/uv.lock` (moving Ruff repo-wide formatting config to `ruff.toml` or keeping `[tool.ruff]` explicit for repo Python scripts).
- Update `uv` invocations in `rs/xtask`, `sdk/justfile`, `quest.toml` / `sh/`, and `.github/workflows/` to pass `--project sdk/py` (or run from `sdk/py`).
- Verify `just sdk check --lang py`, `ruff check`, and `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) lands and deletes `[tool.maturin]` from root `pyproject.toml`; check with `git grep 'tool.maturin' pyproject.toml` returning no match.

## Required

- [Collapse language bindings under sdk/ with a shared sdk/manifest.toml](/quest/0.22.0/repo-layout/sdk-directory-and-manifest.md) - creates `sdk/py/`

## Related

- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - removes maturin from root `pyproject.toml`
