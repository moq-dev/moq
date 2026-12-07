# [S] Expose the standby opt-in in libmoq and the bindings

## Goal

`moq-net`'s `origin::Config::standby` and the relay's `cluster.standby` ship on
`main`, but libmoq and the bindings can't turn the standby on. Add the opt-in back
to `moq_origin_config` (`rs/libmoq/src/api.rs`), the UniFFI `MoqOriginConfig`
(`rs/moq-ffi/src/origin.rs`), Python's `OriginProducer` (`py/moq-rs/moq/origin.py`),
and Swift's `OriginProducer` (`swift/Sources/Moq/Origin.swift`), with the docs and
FFI tests [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) had.

## Plan

Decided 2026-12-06 (maintainer, on the revert of #10314's bindings): ✅ revert
only the binding surface for the 0.22 additive phase and keep the Rust and relay
opt-in (rejected: reverting all of #10314). A new field on the C struct changes
its layout, and the UniFFI record field breaks callers that construct it
positionally, so this waits for the API phase. Re-apply #10314's diff to those
files.

Public API: `standby` on `moq_origin_config`, `MoqOriginConfig`, and the Python
and Swift origin constructors. Wire: none.

## Waiting

- Maintainer (action): open the API phase before this lands. Check: `version.json` reads
  `"minor": "0.22"` and `"phase"` is `"api"` or `"wire"`.

## Related

- [failover](/quest/m3/route-health/failover.md) - the Rust standby these expose
