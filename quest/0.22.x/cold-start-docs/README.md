# Cold-start LLM documentation, examples, and guardrails

## Goal

Make `moq-dev/moq`'s LLM-facing documentation bundles, skill, factual crate and package docs, canonical executed Rust and TypeScript examples, and `Session` `#[must_use]` guardrail accurate enough that a fresh coding agent with zero prior context can one-shot real Rust and TypeScript MoQ applications without hitting legacy-name, lifecycle, auth, or feature-flag traps.

Non-goals: duplicating link, polyfill, and stale-version cleanups in [docs-links-and-cleanup](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) or registry deprecation notices in [retired-names](/quest/0.22.0/release/retired-names.md); duplicating `0.23` breaking work ([drop-no-async-feature](/quest/0.23/drop-no-async-feature.md), [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md), [routes-start-hidden](/quest/0.23/routes-start-hidden.md), [group-finish-end](/quest/0.23/group-finish-end.md), [js-connection-controls-spike](/quest/0.23/js-connection-controls-spike.md), [remove-deprecated-apis](/quest/0.23/remove-deprecated-apis.md)); duplicating marketing-site copy tracked in `moq-dev/moq.dev#330`; recreating recurring generic `audit-docs` quests; or maintaining an in-repo LLM eval harness.

## Plan

All children are patch-safe (`phase = "additive"` compatible, with no breaking public API or wire changes) and independently landable in parallel with no `Required` edges between them.

## Related

- [Add sh/docs-links.py, fix stale crate/site docs, split kuic FORK.md, and retire stale .github/ audits](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) - sibling `0.22.x` doc-link and stale-polyfill cleanup
- [Retired package names point at their replacements](/quest/0.22.0/release/retired-names.md) - registry deprecation notices for retired crate and npm names
- [Audit additive API changes for better breaking shapes](/quest/0.23/audit-api.md) - tracks the `0.23` `moq-json` consumer and `Timestamp.now()` audit inputs
