Repository-specific review rules for `moq` (extends Quest's shared review rules, read from the base branch).
[RISK.md](RISK.md) defines low, medium, and high risk tiers; judge a PR's tier by it.

# Checks

- **Layer**: does logic live where it belongs (library vs runtime adapter, app vs relay, moq-lite model vs IETF layer, our crate vs upstream)? Does a package boundary leak?
- **Public API & wire**: would we support this shape for years, in every language? Look for foot-guns, names tied to today's implementation, surfaces that could merge, and unneeded exports. Check that API/wire changes appear under Impact, with breaking ones marked `!`.
- **Return what callers use**: an outcome enum earns its place only when callers handle variants differently. Flag enums callers collapse identically, `bool`/`Option`/`Poll`/`Result` in disguise, and error variants representing normal outcomes.
- **Bounds**: can a peer grow a queue or map here, or make one message cost more than linear work? Hold latest state per key, or bound it per `AGENTS.md`, never one entry per event.

# Models

For changes to [MoQ state machines](rs/moq-net/verify/README.md) or [routing](rs/kixel-net/verify/README.md), run the affected code-level checks on the head. Check that the search exercises the changed transitions, distinguishes states with different outcomes, and can reach the case it claims to cover. For liveness, check which events the model assumes will eventually happen.

[Warm pulls](rs/kixel-net/verify/warm/README.md) still use a separate TLA+ model. When a PR changes a file in its Coverage table, run `just test tla rs/kixel-net/verify/warm` on the head. Flag covered changes the model misses, changed results inconsistent with `\* Open finding:`, and a sync commit left behind the PR's base.

# Not findings

- Detecting a peer's duplicate/reused IDs or a publisher's reused sequences when only the sender's own requests/broadcast suffer.
- A compatibility shim, deprecation path, or migration for something no release has shipped (check `release` and tags; `main` and `-wip` wire versions break freely).
- A `moq-transport` MUST or "spec violation" with no behavioral consequence, or extra machinery for an IETF-only feature `moq-lite` lacks.
- Cross-node or cross-session waiting to close a rare race (reporting current state and accepting rare undercounts is intended).
- API-report union order for object variants with no shared tag or a shared tag value (tie-broken by text) or references (sorted by export location): a compatible change there can read as a break, which fails `--deny` closed, by maintainer decision (https://github.com/moq-dev/moq/pull/10924#issuecomment-7523690879; see `sortUnion` in `js/common/api.ts`).
- Cross-language parity without first confirming the other side implements the feature.
