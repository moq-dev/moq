# [S] Revert moq-lite-08-wip placeholder version until 0.23

## Goal

The empty `moq-lite-08-wip` off-by-default protocol alias introduced in [moq-dev/moq#10847](https://github.com/moq-dev/moq/pull/10847) is removed from `moq-net` and `@moq/net` until `0.23` actually introduces `lite-08` wire changes.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ revert `#10847` and restore `moq-lite-08-wip` in `0.23` via [kixel-net/moq-service](/quest/0.23/kixel-net/moq-service.md) when `lite-08` actually diverges from `lite-07` (rejected: shipping an identical placeholder ALPN/version in `0.22.x`).

Steps:
- Revert `#10847` across `rs/moq-net` (`ALPN_LITE_08_WIP`, `Version::Lite08Wip`, version table entries, tests), `js/net` (ALPN/version entries and tests), `rs/moq-tokio/src/{listen,connect}.rs`, `test/interop/interop.toml`, `moq-interop` / `moq-relay` / CLI version lists, and docs (`doc/bin/relay/{config,cluster}.md`, `doc/concept/moq-lite.md`, and `drafts/` if touched).
- Verify `just api-diff --deny --changed=origin/release rust js` passes cleanly and `just test interop --all` passes.

Public API: removes unpublished `moq-lite-08-wip` version constant/variant. Wire: removes unpublished off-by-default `moq-lite-08-wip` ALPN.

## Related

- [Run hop-by-hop MoQ as a kixel-00-wip service and strip routing from moq-lite-08-wip](/quest/0.23/kixel-net/moq-service.md) - re-adds `moq-lite-08-wip` version and ALPN plumbing in `0.23` without relay routing
