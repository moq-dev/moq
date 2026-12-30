# [M] Turn recurring Rust AGENTS.md prose rules into sh/rs/scan.py ratchets

## Goal

Enforce four recurring Rust rules mechanically in `sh/rs/scan.py` (with shrinking `.allow` files for any justified exceptions), fix the live error-variant control-flow branching in `rs/moq-hls/src/import.rs:991-1121`, and delete the superseded prose lines from `AGENTS.md` and `rs/AGENTS.md`, narrowing a rule instead where it also covers code no ratchet scans:

1. No protocol version branching outside `moq-net`, `moq-wire*`, and `qmux` (mirroring JS's `js/common/no-external-version-branch.grit`).
2. No error-variant branching in library code (outside documented HTTP/FFI edge status mapping).
3. No `tokio::sync` or `tokio::select!` in library code (beside `sh/rs/spawn.py` and `sh/rs/interval.py`).
4. No hardcoded nonzero `size_of::<T>()` byte budgets (`<= N` or `== N`), keeping structural checks (`== 0` and `size_of::<A>() == size_of::<B>()`).

Non-goals: refactoring HTTP/FFI edge status-code mapping (explicitly allowed by `AGENTS.md`), rewriting binaries or test-only code, or changing any public Rust API or wire format.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):
- ✅ Replace all four prose rules with mechanical ratchets in `sh/rs/scan.py`, fix `rs/moq-hls/src/import.rs`'s error-variant branching inline, and delete the redundant prose from `AGENTS.md` and `rs/AGENTS.md` once enforced (rejected: keeping prose-only enforcement).

### Steps

1. **Protocol version branching ratchet (`sh/rs/scan.py`):**
   - Scan library code under `rs/` excluding `rs/moq-net/`, `rs/moq-wire*/`, and `rs/qmux/` (using `spawn.py`'s `library_files`, which strips comments, strings where appropriate, and `cfg(test)` items; scan string literals explicitly for `"moq-lite-"` / `"moq-transport-"` equality/match comparisons as well as `Version::` / `Draft::` pattern matches, without flagging log/display reporting).
   - Start with zero exceptions (or document any justified legacy hit in an allowlist). Once active, narrow `Code outside moq-net may report protocol versions but never branch on them.` in `AGENTS.md` to the scopes no ratchet covers (Rust binaries and bindings; `no-external-version-branch.grit` already covers JS), deleting it only if the ratchet covers those too.
2. **Opaque-error ratchet + `rs/moq-hls/src/import.rs` fix:**
   - Refactor `rs/moq-hls/src/import.rs:991-1121` (`Error::ResourceRefused`, `Error::Decode`, `Error::PlaylistEnded` control-flow branching, and both `Error::settled` calls, which match `Self::PlaylistEnded` in `rs/moq-hls/src/error.rs:241`) so `step` / `ingest` returns a typed outcome enum distinguishing fatal vs retryable/recoverable outcomes rather than matching `Error::*` variants (following `#14967`'s `TextError` fix).
   - Add a ratchet in `sh/rs/scan.py` + `sh/rs/error-branch.allow` flagging `match` / `matches!` / `if let` patterns on `*Error::` (including `moq_net::Error`, `StreamError`, `SessionError`, and crate `Error::` variants) and on `Self::` inside an error type's own `impl` in library code, listing only justified HTTP/FFI edge status-mapping files in the allowlist with explicit reasons. Once active, narrow `Treat errors as opaque failures...` in `AGENTS.md` to the scopes no ratchet covers (binaries and other languages) rather than deleting it.
3. **`tokio::sync` and `tokio::select!` ratchet (`sh/rs/scan.py`):**
   - Add ratchets + shrinking allowlist (`sh/rs/tokio-sync.allow` or combined allowlist) for `tokio::sync` and `select!` in library code (using `library_files`), then remove `select!` and `tokio::sync` from `rs/AGENTS.md`.
4. **Hardcoded `size_of::<T>()` budget ratchet (`sh/rs/scan.py`):**
   - Scan all `.rs` files (including tests, where struct-size assertions live) for `size_of::<...>() <= <nonzero>` or `== <nonzero>` (allowing `== 0`, `size_of::<A>() == size_of::<B>()`, and `align_of`), then delete `Never hardcode struct byte budgets...` from `rs/AGENTS.md`.
5. **Tests and verification:**
   - Add unit tests (`sh/rs/scan.test.py`, registered in `sh/gh/tooling-tests.py` and `quest.toml` if needed) with positive and negative fixtures for every new ratchet.
   - Run `just rs lint`, `just rs fast moq-hls`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Replace TextError variant and string branching in moq-hls text export](https://github.com/moq-dev/moq/pull/14967) - prior manual fix of the same opaque-error rule
- [Guard library intervals and protocol version branches in JS](https://github.com/moq-dev/moq/pull/14414) - JS precedent (`no-external-version-branch.grit`, `no-polling-interval.ts`)
