# [XS] Ask contributors to open an issue first for new features and API changes

## Goal

Update `CONTRIBUTING.md`, `README.md`, and add a brief 2-3 line `.github/PULL_REQUEST_TEMPLATE.md` asking outside contributors to open an issue before submitting new features or public API/wire changes without an existing `quest/`, reducing unaligned PR churn while keeping bug fixes and quest-backed PRs direct and without banning unsolicited PRs.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11061](https://github.com/moq-dev/moq/issues/11061). Placed in `0.22.x-later` as Wave 2 contributor docs hygiene.

Verified state on `main`:
- `CONTRIBUTING.md:21-35, 55-62` and `README.md:159` encourage PRs and mention issues for brainstorming, but do not ask outside contributors to open an issue before submitting new features or public API/wire changes without a `quest/`.
- `.github/PULL_REQUEST_TEMPLATE.md` does not exist on `main`.

Implementation guidance:
- Add a concise note in `CONTRIBUTING.md` (`# PRs` and `# AI`) and `README.md` asking contributors to open an issue first for new features or public API/wire changes that are not already tracked in `quest/`, while noting bug fixes and quest-backed PRs can open directly.
- Add a short `.github/PULL_REQUEST_TEMPLATE.md` (2-3 lines, no checkbox boilerplate) reminding PR authors to link the issue or `quest/` file and to open an issue first for new features or API changes.

Public API: none. Wire: none.

## Closes

- [#11061](https://github.com/moq-dev/moq/issues/11061)
