The UniFFI core for all non-Rust/JS bindings (proc macros, no `.udl`). Generic UniFFI rules live in `quest context uniffi`.

- Rust owns capture, codecs, and rendering; bridge native surfaces as opaque handles (`CVPixelBuffer`, `HardwareBuffer`, `Surface`) with no Swift/Kotlin media stack beside it.
- UniFFI allows one namespace per crate, so names carry the type (`MoqJsonSnapshotProducer`). Layers above `moq-net` take and close the wrapped handle.
- In `/py`, `moq-ffi/` (`import moq_ffi`) is generated UniFFI re-exports and `moq-rs/` (`import moq`) is the ergonomic wrapper. Each layer above `moq-net` is a `moq.<layer>` submodule with its own `__all__`, mirroring Rust and extending via keyword args (`moq.json` is the template).
- New variants of caller-read open enums map to `Unknown` until an API cut (inside an existing declaration, `sh/api-diff` breaks on a new enum variant or field; only a new object method adds, not one an exported trait such as `Eq` or `Display` derives).
- Frozen wrappers (`go/`, `swift/`, `kt/`) run nightly rather than per PR; run `just go check` (and check Swift/Kotlin signatures) when breaking existing `moq-ffi` exports. `rs/libmoq` is frozen at 0.22 (bug-fix only; new C features land in generated `c/moq`).
- Tests reading decoded media pass no max delay (`None`, `nil`, `MaxUnlimited`): a zero max skips groups on wall clock under load.
