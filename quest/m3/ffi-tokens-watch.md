# [M] Expose per-token verdicts (Tokens::watch) across moq-ffi and all bindings

## Goal

`moq-ffi` (`MoqTokens`) and every binding wrapper (Python, Go, Swift, Kotlin, Dart, C, C++) expose per-token verdicts (`watch` / `TokenStatus { verdict, grant }`) mirroring Rust (`moq_net::auth::Tokens::watch`) and JS (`Connection.watch`) from [moq-dev/moq#10353](https://github.com/moq-dev/moq/pull/10353).

Non-goals: changing Rust or JS token verdict semantics.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10831](https://github.com/moq-dev/moq/issues/10831) per `AGENTS.md` Cross-Package Sync.

Today `rs/moq-ffi/src/session.rs:730-759` exposes `MoqTokens::set` and `answered` (and `go/wrapper.Tokens` mirrors only `Set` and `Answered`), without `watch`.

Steps:
- Add `MoqTokens::watch` and `MoqTokenStatus { verdict, grant }` (or matching UniFFI handle/record) in `rs/moq-ffi/src/`.
- Update every binding wrapper and generated layer together: Python (`py/moq-ffi` + `py/moq-rs`), Go (`go/wrapper.Tokens` + generated bindings), Swift, Kotlin, Dart, C, and C++ (plus `rs/libmoq` if still active).
- Add tests covering refusal and revocation identification across bindings, and run `just test interop --all`.

Public API: additive across `moq-ffi` and all 7 binding wrappers (sorts to `m2` additive). Wire: none.

## Required

- [Expose per-token auth verdicts](/quest/m3/net-token-verdicts.md) - lands `moq_net::auth::Tokens::watch` ([moq-dev/moq#10353](https://github.com/moq-dev/moq/pull/10353))

## Closes

- [#10831](https://github.com/moq-dev/moq/issues/10831)
