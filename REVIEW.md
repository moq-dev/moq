Repository-specific review rules for `moq`. [RISK.md](RISK.md) defines low, medium, and high risk tiers.

# Checks

- **Layer**: does logic live where it belongs (library vs runtime adapter, app vs relay, moq-lite model vs IETF layer, our crate vs upstream)?
- **Public API & wire**: would we support this shape for years, in every language? Check that API/wire changes appear under Impact, with breaking ones marked `!`, and that Rust/JS/FFI/draft counterparts stay in sync.
- **Return what callers use**: flag outcome enums callers collapse identically, `bool`/`Option`/`Poll`/`Result` in disguise, and error variants representing normal outcomes.
- **Bounds**: can a peer grow a queue or map here? Hold latest state per key, or bound by credit the peer already spent, never one entry per event.
- **Models**: when a PR changes a file in a `verify-*` skill's Coverage table (or `js/*/verify/README.md`), run that model and flag unmirrored logic or stale sync commits.

# Not findings

- Detecting a peer's duplicate/reused IDs or a publisher's reused sequences when only the sender's own requests/broadcast suffer.
- A compatibility shim or deprecation path for something no release has shipped (`main` and `-wip` wire versions break freely).
- A `moq-transport` MUST with no behavioral consequence, or extra machinery for an IETF-only feature `moq-lite` lacks.
- Cross-node or cross-session waiting to close a rare race.
- Cross-language parity without first confirming the other side implements the feature.
