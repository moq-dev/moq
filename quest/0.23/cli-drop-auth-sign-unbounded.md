# [XS] Drop --unbounded from moq-cli auth sign

## Goal

Remove `--unbounded` from `moq-cli auth sign` so every CLI-minted JWT carries an explicit expiration (`--ttl`, defaulting to `1h`, or `--expires`), enforcing `AGENTS.md`'s rule that the signer bounds token lifetime.

Non-goals: removing `Claims::expires: Option<...>` from `moq-auth`'s low-level verifier/schema (existing tokens or third-party issuers may still be inspected by `moq-auth`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Drop `moq-cli auth sign --unbounded` in `0.23`, while keeping `runtime.pin` for `parked/shard-default.md` NUMA benchmarking (rejected: dropping `runtime.pin`; keeping `--unbounded`).

Steps:
- `rs/moq-cli/src/auth.rs`: remove `--unbounded` from `Sign` args (lines 215–225) and its branch in `sign()`, keeping `--ttl` (default `1h`) and `--expires` (mutually exclusive). Report `--unbounded` through `moq_tokio::cli::Deprecated` if `moq-cli auth` uses it, or reject cleanly as an unknown flag with migration notes in `## Impact`.
- Update `rs/moq-cli` tests, scripts, and `doc/` pages referencing `auth sign --unbounded`.
- Mark PR with `!` and document under `## Impact` for `MIGRATE.md`.

Public API: breaking CLI flag removal (`moq auth sign --unbounded`). Wire: none.
