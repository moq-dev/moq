# [S] Move @moq/common doc/lint tools and package-level playwright/fast-check to root devDependencies

## Goal

Move repo-only documentation, API-lint, and test tooling (`typedoc`, `publint`, `@babel/parser` from `js/common/package.json` runtime `dependencies`; `playwright` and `fast-check` from package-level `devDependencies` across `js/*/package.json`) into root `package.json` `devDependencies` so downstream Bun workspaces mounting `moq/js/*` submodules stop pulling ~35 unused doc/lint packages and browser test binaries into their `bun.lock` and `node_modules`.

Non-goals: changing any published `@moq/*` package's runtime `dependencies`, public TypeScript APIs, or Vite plugin exports (`@moq/common/vite-plugin-worklet`, `@moq/common/vite-plugin-libav`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ combine [moq-dev/moq#14051](https://github.com/moq-dev/moq/issues/14051) (`@moq/common` runtime dep split) and [moq-dev/moq#14060](https://github.com/moq-dev/moq/issues/14060) (rooting `playwright`/`fast-check`) into one `0.22.0/dep-trim` quest so `bun.lock` and workspace manifests update cleanly in a single PR.

Verified state on `main`:
- `js/common/package.json:15-22`: declares `@babel/parser`, `publint`, and `typedoc` in runtime `dependencies` alongside `vite`, `rolldown`, and `@moq/clock`, even though downstream submodule consumers (such as `moq-dev/studio`) only import `./vite-plugin-worklet` or `./vite-plugin-libav`, while `typedoc`/`publint`/`@babel/parser` are used only by repo scripts (`js/common/api.ts`, `js/common/package.ts`, `js/common/constructors.ts`, `js/common/coverage-symbols.ts`, `js/common/deps.ts`).
- Seven workspace packages declare `playwright` and/or `fast-check` in package-level `devDependencies`: `js/hang/package.json:34`, `js/json/package.json:29`, `js/net/package.json:32-33`, `js/publish/package.json:47`, `js/qmux/package.json:27`, `js/signals/package.json:24`, and `js/watch/package.json:48`.

Steps:

1. Move `@babel/parser`, `publint`, and `typedoc` out of `js/common/package.json` `dependencies` into root `package.json` `devDependencies` (keeping `vite`, `rolldown`, and `@moq/clock` in `js/common/package.json` and keeping `patchedDependencies["typedoc@0.28.20"]` in root `package.json`). Verify whether `js/common/deps.ts` or any workspace dependency check needs an exemption/rule update for root-hoisted repo scripts.
2. Move `playwright` and `fast-check` from `js/{hang,json,net,publish,qmux,signals,watch}/package.json` `devDependencies` into root `package.json` `devDependencies` (keeping `bench/browser` or standalone test workspaces working).
3. Run `bun install` to regenerate `bun.lock`, reporting before/after package counts in the PR body and confirming a simulated downstream workspace mounting `js/common` + `js/{net,watch,publish,hang,json,qmux,signals}` installs neither `typedoc`/`publint`/`@babel/parser` nor `playwright`/`fast-check`.
4. Verify `just js check`, `just js test`, `just doc build`, `just api-diff --deny --changed=origin/main`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14051](https://github.com/moq-dev/moq/issues/14051)
- [#14060](https://github.com/moq-dev/moq/issues/14060)
