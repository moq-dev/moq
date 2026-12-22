# [S] Expose the standby opt-in in libmoq and the bindings

## Goal

`moq-net`'s `origin::Config::standby` and the relay's `cluster.standby` ship on
`main`, but libmoq and the bindings can't turn the standby on. Add the opt-in back
to `moq_origin_config` (`rs/libmoq/src/api.rs`), the UniFFI `MoqOriginConfig`
(`rs/moq-ffi/src/origin.rs`), and every retained language wrapper (Python, Swift, Go,
Kotlin, and C++ per `AGENTS.md` Cross-Package Sync), with the docs and
FFI tests [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) had.

## Plan

Decided 2026-12-06 (maintainer, on the revert of #10314's bindings): ✅ revert
only the binding surface for the 0.22 additive phase and keep the Rust and relay
opt-in (rejected: reverting all of #10314). A new field on the C struct changes
its layout, and the UniFFI record field breaks callers that construct it
positionally, so this waits for the API phase. Start from #10314's diff to those
files, with `standby` as an optional duration instead of its boolean.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ cover Go, Kotlin,
and C++ wrappers alongside Python and Swift when adding the field to
`MoqOriginConfig` (per `AGENTS.md` Cross-Package Sync; Dart dropped 2026-12-10
per [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332)).

Public API: an optional `standby` duration on `moq_origin_config`,
`MoqOriginConfig`, and every language wrapper's origin constructor/config, unset
meaning off, matching `origin::Config`. A zero duration is an error in each, as
in Rust, so C needs a way to say unset that isn't zero. Wire: none.

## Waiting

- Maintainer (action): open the breaking phase before this lands. Check: `version.json`'s
  `"phase"` is `"breaking"`.

## Required

- [standby-duration](/quest/0.23/standby-duration.md) - switch `standby` to an optional duration first so the bindings never ship the boolean

## Related

- [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) - the Rust standby these expose
