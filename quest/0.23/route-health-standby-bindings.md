# [S] Expose the standby opt-in in the bindings

## Goal

`moq-net`'s `origin::Config::standby` and the relay's `cluster.standby` ship on
`main`, but the bindings can't turn the standby on. Add the opt-in back
to the UniFFI `MoqOriginConfig` (`rs/moq-ffi/src/origin.rs`) and active language wrappers (Python, C++, and generated C per `AGENTS.md` Cross-Package Sync, keeping frozen Go, Swift, and Kotlin compiling), with the docs and
FFI tests [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) had.

## Plan

Decided 2026-12-06 (maintainer, on the revert of #10314's bindings): ✅ revert
only the binding surface for the 0.22 additive phase and keep the Rust and relay
opt-in (rejected: reverting all of #10314). A new field on the C struct changes
its layout, and the UniFFI record field breaks callers that construct it
positionally, so this waits for the API phase. `libmoq` is excluded:
[0.22 is its final line](/quest/parked/c-retire.md). Start from #10314's diff to those
files, with `standby` as an optional duration instead of its boolean.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ cover Go, Kotlin,
and C++ wrappers alongside Python and Swift when adding the field to
`MoqOriginConfig` (per `AGENTS.md` Cross-Package Sync; Dart dropped 2026-12-10
per [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332)).

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ narrow new wrapper additions here to active wrappers (`py/`, `cpp/`, and generated `c/`), keeping frozen `go/`, `swift/`, and `kt/` compiling cleanly per `AGENTS.md` (superseding the 2026-12-07 Go/Kotlin/Swift wrapper parity requirement).

Public API: an optional `standby` duration on `MoqOriginConfig` and active language wrappers' origin constructor/config (`py/`, `cpp/`, `c/`), unset
meaning off, matching `origin::Config`. A zero duration is an error in each, as
in Rust, so generated C needs a way to say unset that isn't zero. Wire: none.

## Waiting

- Maintainer (action): open the breaking phase before this lands. Check: `version.json`'s
  `"phase"` is `"breaking"`.

## Required

- [standby-duration](/quest/0.23/standby-duration.md) - switch `standby` to an optional duration first so the bindings never ship the boolean

## Related

- [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) - the Rust standby these expose
