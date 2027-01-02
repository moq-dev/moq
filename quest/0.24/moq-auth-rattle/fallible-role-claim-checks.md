# [M] Expose fallible, role-separated claim checks in canonical Rattle moq_auth

## Goal

Expose a borrowed or fallibly allocating claim-check API in canonical Rattle `rattle/moq_auth` (usable by downstream Rattle consumers compiled with `never_panics`, `total`, and `fallible_allocations` without heap error formatting) that validates token IDs, enforces the key ceiling, and returns rooted prefixes independently for every role (`publish`, `subscribe`, `push`, `listen`), backed by Rattle confinement proofs and allocation-refusal sweeps.

Non-goals: duplicating `moq-auth` policy rules in downstream repositories; modifying `moq-dev/metrics` directly (tracked in `moq-dev/metrics#109`); rewriting HTTP/JSON/JWT shells here (tracked separately in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md)).

## Plan

Decided 2027-01-02 (afk, /quest-afk): stage this in `quest/0.24/moq-auth-rattle/` right after [rs-cutover.md](/quest/0.24/moq-auth-rattle/rs-cutover.md) moves canonical `rattle/moq_auth` into `moq` (folding push/listen role separation parity into `rs-cutover.md` and keeping [js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md) in parity) - `moq-dev/metrics#142` already merged using opaque credentials while `moq-dev/metrics#109` waits on canonical `rattle/moq_auth`, avoiding throwaway work against `rattle2`'s retired snapshot (alternatives: pull into `0.23.x` ahead of `moq-auth-rattle`, or close).

### Verified baseline on `main`

- `rs/moq-auth/src/claims.rs:100` (`Claims::covers`) and `rs/moq-auth/src/wire.rs`: distinguish all four roles (`publish`, `subscribe`, `push`, `listen`) independently.
- `rattle/kixel_net/src/prefix.rt:272,283,291,351`: `Prefix` parsing and set construction currently call `.to_string()` (including when formatting `InvalidPrefix::Wildcard` / `InvalidPrefix::InvalidSegment`) and `Vec::with_capacity`, which can abort under `fallible_allocations`.
- `rattle/paths/src/lib.rt:41`: `String::with_capacity(path.len())` allocates infallibly.
- `TokenId::decode` in the upstream `rattle/moq_auth` snapshot also allocates via `.to_string()`, which fails `fallible_allocations` callers on untrusted input.

### Implementation steps

1. **Borrowed / fallible-allocation primitives in `rattle/paths`, `rattle/kixel_net`, and `rattle/moq_auth`:**
   - Add borrowed or fallibly allocating variants (avoiding heap-allocated error strings on malformed paths/segments/wildcards) for prefix validation/rooting, path normalization (`rattle/paths/src/lib.rt:41`), prefix-set construction (`rattle/kixel_net/src/prefix.rt:272,283,291,351`), and `TokenId` validation/decoding so untrusted claims never abort when allocations fail.
   - Expose a canonical `rattle/moq_auth` API that validates token IDs, checks the key ceiling, and yields or visits rooted prefixes independently per role (`publish`, `subscribe`, `push`, `listen`) under `never_panics`, `total`, and `fallible_allocations`.
   - Keep `rs/moq-auth` and [js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md) aligned with the canonical role-separated API (no hand-mirrored divergence).
2. **Confinement proofs & allocation-refusal sweeps:**
   - Prove per-role permission confinement in Rattle MIR specs/proofs, explicitly proving that `publish`-only grants never authorize `push`, `subscribe`-only grants never authorize `listen`, and rooted prefix construction respects `root` confinement across all four roles.
   - Add a downstream-style Rattle consumer harness compiled with `never_panics`, `total`, and `fallible_allocations` exercising untrusted claims (including malformed paths, wildcards, over-limit segments, invalid token IDs, and exceeded key ceilings) with a **per-allocation refusal sweep** (failing the *k*-th allocation for every `k = 0..N`) confirming clean `Err` returns and zero panics/aborts.
   - Add negative controls confirming that removing role separation or reintroducing infallible allocation fails the confinement proof / allocation-refusal sweep.
3. **Verify & upload MIR:**
   - Run `snek prove --write`, `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, `just rs fast moq-auth`, and `just ci`.

Public API: additive in `rattle/moq_auth` (and `rattle/paths` / `rattle/kixel_net` fallible/borrowed helpers; keep `rs/moq-auth` and `@moq/auth` parity). Wire: none.

## Role

- advice - Rattle MIR confinement proofs and `never_panics`/`total`/`fallible_allocations` API design in `rattle/moq_auth`

## Required

- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - moves canonical `rattle/moq_auth` into `moq` with `publish`/`subscribe`/`push`/`listen` role separation parity

## Closes

- [#15234](https://github.com/moq-dev/moq/issues/15234)

## Related

- [Graduate @moq/auth (js/auth) authorization core to wasm32 via snek js](/quest/0.24/moq-auth-rattle/js-cutover.md) - keeps `@moq/auth` in parity with canonical `rattle/moq_auth` role separation
- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent `rattle/moq_auth` graduation issue

## Hosts

- linux - `snek prove --write` / `--check`, `snek upload --check`, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
