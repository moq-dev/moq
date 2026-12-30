# [S] Mark kixel_net::route::node::Attr non_exhaustive and settle link route::Node layout

## Goal

Clean up the `0.22.x` additive `kixel-net` routing workaround now that `0.23` (`phase = "breaking"`) is open: mark `kixel_net::route::node::Attr` `#[non_exhaustive]` (providing a clean constructor/builder so external callers remain forward-compatible) and settle whether [`kixel_net::link`](/rs/kixel-net/src/link/mod.rs) keeps one `route::Node` per service or folds them into one service-keyed `Node`, keeping `rattle/kixel_{route,node}` and their `ported.txt` parity hashes in sync.

Non-goals: flipping `moq-relay`'s `[kixel]` default to on ([lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md)), or changing wire formats.

## Plan

[Route symmetry](https://github.com/moq-dev/moq/pull/14893) has landed. This cleanup can proceed independently of [relay defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md), the host cutovers and JS `@kixel/net`.

Steps:
- Mark `kixel_net::route::node::Attr` (`rs/kixel-net/src/route/node.rs`) `#[non_exhaustive]` (with constructors/setters if needed by callers) and update all workspace callers.
- Evaluate whether `kixel_net::link` (`rs/kixel-net/src/link/`) stays simpler with one `route::Node` per service or folded into a single service-keyed `Node`, apply the chosen shape cleanly, and record the rationale in PR `## Decisions`.
- Keep `rattle/kixel_route`, `rattle/kixel_node`, and their `ported.txt` hashes / `rattle/parity` tests in sync if `rs/kixel-net/src/route/node.rs` changes.
- Mark the PR title `!`, record the breaking `Attr` / `link` changes in PR `## Impact`, and run `just check` and `just rattle`.

Public API: breaking in `kixel-net` (`#[non_exhaustive]` `kixel_net::route::node::Attr`, plus any `kixel_net::link` `route::Node` API consolidation). Wire: none.

## Related

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - sibling `0.23` Kixel quest this was split out of
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - `0.24` Rattle port matches whatever `kixel_net::link` `Node` layout settles here
