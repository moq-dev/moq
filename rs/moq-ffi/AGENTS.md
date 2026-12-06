The UniFFI core for all non-Rust/JS bindings (proc macros, no `.udl`).

- Rust owns capture, codecs, and rendering; bridge native surfaces as opaque handles (`CVPixelBuffer`, `HardwareBuffer`, `Surface`) with no Swift/Kotlin media stack beside it.
- UniFFI allows one namespace per crate, so names carry the type (`MoqJsonSnapshotProducer`). Layers above `moq-net` take and close the wrapped handle.
- New variants of caller-read open enums map to `Unknown` until an API cut.
- Go handles must be released from the goroutine that ran the call.
- Tests reading decoded media pass no max delay (`None`, `nil`, `MaxUnlimited`): a zero max skips groups on wall clock under load.
