Repository-specific review rules for `moq`. [RISK.md](RISK.md) defines low, medium, and high risk tiers.

# Checks

- **Layer**: does logic live where it belongs (library vs runtime adapter, app vs relay, moq-lite model vs IETF layer, our crate vs upstream)?
- **Public API & wire**: would we support this shape for years, in every language? Check that API/wire changes appear under Impact, with breaking ones marked `!`, and that Rust/JS/FFI/draft counterparts stay in sync.
- **Return what callers use**: flag outcome enums callers collapse identically, `bool`/`Option`/`Poll`/`Result` in disguise, and error variants representing normal outcomes.
- **Bounds**: can a peer grow a queue or map here? Hold latest state per key, or bound by credit the peer already spent, never one entry per event.
- **Models**: when a PR changes a file in a `verify-*` skill's Coverage table (or `js/*/verify/README.md`), run that model and flag unmirrored logic or stale sync commits.

# State

Flag new or changed lifecycle code that breaks these (make bad combinations unrepresentable rather than checking them at runtime):

- **One enum per lifecycle**: phases are one enum/union whose variants carry their data. Flag flags/`Option`/errors beside an enum, duplicated terminal state, `.expect()`/call-order-dependent data, and one-shot handles taken before validation.
- **Terminal after the work**: mark finished/closed/answered only after fallible work (or record failure as terminal state). Use consuming methods like `finish(self)`. Flag "done" set before a fallible flush/write.
- **One lock per value**: never guard one value with two locks or split it across atomics. Where a lock-free atomic mirrors locked state to avoid lock nesting, publish it with `Release` before dropping the write guard that wakes waiters, and have paired `poll_*` checks read the same predicate.

# Tests

Flag unit tests waiting on the real clock in any language, including `kio::clock` or `@moq/clock` before a paused, simulated, or `Manual` clock is installed. Only tests driving real sockets, devices, or processes may opt out via `host_time()` / `hostTime()`.

# Not findings

- Detecting a peer's duplicate/reused IDs or a publisher's reused sequences when only the sender's own requests/broadcast suffer.
- A compatibility shim or deprecation path for something no release has shipped (`main` and `-wip` wire versions break freely).
- A `moq-transport` MUST with no behavioral consequence, or extra machinery for an IETF-only feature `moq-lite` lacks.
- Cross-node or cross-session waiting to close a rare race.
- Cross-language parity without first confirming the other side implements the feature.
