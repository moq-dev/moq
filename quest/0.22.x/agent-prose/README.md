# Trim agent-facing prose and enforce rules mechanically

## Goal

Cut stale, contradictory, and duplicated agent-facing prose across `moq-dev/moq` (`AGENTS.md`, nested `AGENTS.md` files, `CONTRIBUTING.md`, `REVIEW.md`, `RELEASE.md`, `doc/setup/repository.md`, and stale crate/site docs) and replace prose-only rules that agents routinely break or let drift with mechanical checks in `just check` and `just ci`, with zero public API or wire changes.

Non-goals: recreating the recurring `audit-docs` or `audit-instructions` quests pruned in [moq-dev/moq#13885](https://github.com/moq-dev/moq/pull/13885); duplicating work already owned by open PRs or quests (`CONTRIBUTING.md` auto-merge in [moq-dev/moq#14023](https://github.com/moq-dev/moq/pull/14023), `ResumeReader.tla` / `verify-resume` retirement in [moq-dev/moq#13987](https://github.com/moq-dev/moq/pull/13987), `FailoverChain.tla` / `verify-failover` retirement in [moq-net-failover-chain](/quest/0.24/formal-invariants/moq-net-failover-chain.md), [retire-dart-publishing](/quest/0.22.0/retire-dart-publishing.md), [drop-no-async-feature](/quest/0.23/drop-no-async-feature.md), [delete-kio-log](/quest/0.23/delete-kio-log.md), [delete-hls-dash](/quest/0.23/delete-hls-dash.md), [drop-moq-cluster](/quest/0.23/kixel-net/drop-moq-cluster.md), [agent/js](/quest/0.23/agent/js.md), [delete-demo-relay-free](/quest/0.22.x/delete-demo-relay-free.md), and the `sdk/` layout pass in [repo-layout](/quest/0.24/repo-layout/README.md)); changing public APIs or wire formats; or upstreaming changes to `kixel-ai/quest`.

## Plan

All children are patch-safe (`phase = "additive"` compatible, no public API or wire breaks) and independently landable in parallel with no `Required` edges between them.

## Related

- [Repository layout, tooling, and boundary cleanup](/quest/0.24/repo-layout/README.md) - runs a final path verification after the `sdk/` collapse
- [Prove moq-net multi-hop failover and retire FailoverChain.tla](/quest/0.24/formal-invariants/moq-net-failover-chain.md) - retires `verify-failover` into `klaw`
