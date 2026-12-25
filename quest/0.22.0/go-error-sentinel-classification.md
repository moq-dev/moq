# [S] Classify exported Go error sentinels in IsAuth, IsShutdown, and RetryOf

## Goal

Go callers passing exported sentinel errors (`moq.ErrUnauthorized`, `moq.ErrForbidden`, `moq.ErrExpired`, `moq.ErrCancelled`, `moq.ErrClosed`, etc., bare or wrapped via `%w`) to `moq.IsAuth`, `moq.IsShutdown`, and `moq.RetryOf` get the same classification as native `*ffi.MoqError` values returned from Rust.

Non-goals: changing `MoqProtocolKind` variants (keeping the full `moq-lite` registry mirror), adding `is_auth` to Rust `moq-net` or JS `@moq/net` (rejected in [docs-and-api-examples](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md)), or changing `MoqCatalog` (tracked in [ffi-catalog-standard-sections](/quest/0.23/ffi-catalog-standard-sections.md)).

## Plan

Decided 2026-12-25 (maintainer, cross-language FFI parity audit & review): ✅ fix Go sentinel classification in `go/wrapper/errors.go` in `0.22.0` while keeping `MoqProtocolKind` as the full registry mirror.

Steps:

1. **Classify exported sentinels (`go/wrapper/errors.go`, `go/wrapper/README.md`)**:
   - Update `IsAuth`, `IsShutdown`, and `RetryOf` in `go/wrapper/errors.go:100-140` so when `nativeError(err)` returns `false`, they fall back to checking exported sentinels via `errors.Is`:
     - `IsAuth`: `ErrUnauthorized`, `ErrForbidden`, `ErrExpired` -> `true`.
     - `IsShutdown`: `ErrCancelled`, `ErrClosed` -> `true`.
     - `RetryOf`: `ErrTransport`, `ErrConnect`, `ErrBusy`, `ErrClosed`, `ErrDropped`, `ErrCancelled` -> `(RetrySame, true)`; any other exported `Err*` sentinel -> `(RetryNever, true)`; unrelated errors -> `(0, false)`.
   - Remove the caveat in `go/wrapper/README.md:179-180` stating that bare sentinels match none of the helpers.
2. **Verification**:
   - Add Go unit tests verifying `IsAuth`, `IsShutdown`, and `RetryOf` on bare and `fmt.Errorf("wrap: %w", ...)` sentinels agree with native Rust-returned errors across every variant.
   - Run `just go check`, `just go test`, and `just ci`.

Public API: none (behavior fix on existing Go error helper functions). Wire: none.

## Related

- [Expose standard hang::Catalog sections in-place on MoqCatalog in 0.23](/quest/0.23/ffi-catalog-standard-sections.md) - sibling FFI catalog parity quest
- [Polish FFI wrapper ergonomics, Swift macOS floor, and Python wheel coverage](/quest/0.22.x/ffi-wrapper-ergonomics-and-packaging.md) - sibling non-breaking binding ergonomics improvements
