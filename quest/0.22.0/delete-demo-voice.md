# [S] Delete demo/voice from moq (relocated to moq.pro)

## Goal

`demo/voice/` (introduced in [moq-dev/moq#11333](https://github.com/moq-dev/moq/pull/11333)), its `demo/justfile` recipes, and its doc/CI references are completely removed from `moq`, leaving the Voice AI worker to live in `moq.pro` (tracked in [moq-dev/moq.pro#7178](https://github.com/moq-dev/moq.pro/issues/7178)).

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ move `demo/voice` out of `moq` into `moq.pro` by deleting it here and filing [moq-dev/moq.pro#7178](https://github.com/moq-dev/moq.pro/issues/7178) (rejected: keeping `demo/voice` in `moq`; deleting without relocating to `moq.pro`). `AGENTS.md` keeps AI agent workers out of the core `moq` repo, and `moq.pro`'s `quest/m2/voice-demo/` is its sole consumer.

Steps:
- Delete `demo/voice/` and any voice-specific recipes or targets in `demo/justfile`, root `justfile`, CI workflows, and docs (`doc/`, `README.md`), keeping shared `demo/python/systemd/install-user-service.sh` intact for `demo/carla`.
- Run `just check` to confirm no broken links, orphan recipes, or dangling CI references remain.

Public API: none. Wire: none.

## Closes

- [#11978](https://github.com/moq-dev/moq/issues/11978)
- [#12133](https://github.com/moq-dev/moq/issues/12133)

## Related

- [moq-dev/moq.pro#7178](https://github.com/moq-dev/moq.pro/issues/7178) - moves `demo/voice` (and optional named-instance systemd support) into `moq.pro`
