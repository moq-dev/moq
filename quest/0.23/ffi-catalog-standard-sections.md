# [M] Expose standard hang::Catalog sections in-place on MoqCatalog in 0.23

## Goal

`MoqCatalog` in `moq-ffi` and all six shipping UniFFI language wrappers exposes non-empty standard `hang::Catalog` sections (`json`, `text`, `thumbnail`, `sync`, `binary`, `stats`, `echo`, `include`) in-place via a dedicated field (`standard_sections`) while keeping `MoqCatalog.sections` strictly for untyped application `ext` keys, so FFI JSON tracks published via `MoqJsonSnapshotProducer`/`MoqJsonStreamProducer` round-trip visibly through `MoqMediaCatalogConsumer` without breaking `sections` -> `set_section()` republishing loops.

Non-goals: adding a throwaway `0.22.x` additive accessor shim (per `AGENTS.md`, defer in-place record field additions to `phase = "breaking"`), changing `rs/libmoq` (frozen per [c-retire](/quest/parked/c-retire.md)), or duplicating `AudioConfig.preference` ([audio-config-preference](/quest/0.23/audio-config-preference.md)) or encoder `Preset`/`Color` ([ffi-video-encoder-preset-color](/quest/0.23/ffi-video-encoder-preset-color.md)).

## Plan

Decided 2026-12-25 (maintainer, cross-language FFI parity audit & PR review): ✅ keep `MoqCatalog.sections` strictly for `catalog.ext` (because `moq_mux::catalog::Producer::new` sets `catalog.sync.clock` on ordinary A/V broadcasts at `rs/moq-mux/src/catalog/producer.rs:849-870`, so writing `sync` into `sections` would break `0.22` callers republishing `sections` via `set_section` with `ReservedSection("sync")` at `rs/hang/src/catalog/ext.rs:99-103`) and expose standard `hang::Catalog` sections in-place on `MoqCatalog` in `0.23` (rejected: populating `MoqCatalog.sections` in `0.22.x`; adding a `0.22.x` side-accessor on `MoqMediaCatalogConsumer`).

Steps:

1. **Add `standard_sections` to `MoqCatalog` (`rs/moq-ffi/src/media.rs`)**:
   - Add `pub standard_sections: HashMap<String, String>` to `MoqCatalog` (`rs/moq-ffi/src/media.rs:124-146`), keeping `pub sections: HashMap<String, String>` exclusively for `catalog.ext` application sections.
   - In `convert_catalog` (`rs/moq-ffi/src/media.rs:681-756`), populate `standard_sections` with canonical JSON strings for every non-empty standard top-level section of `hang::Catalog` (`rs/hang/src/catalog/root.rs:32-99`: `text`, `thumbnail`, `sync`, `json`, `binary`, `stats`, `echo`, `include`), leaving `video` and `audio` exclusively in their typed maps and omitting absent/empty sections.
   - Document clearly on `MoqCatalog` and `MoqMediaCatalogProducer::set_section` that `sections` holds application `ext` keys writable via `set_section`, while `standard_sections` holds read-only standard catalog sections authored via their dedicated producers (such as `MoqJsonSnapshotProducer`/`MoqJsonStreamProducer`).
2. **Update all six shipping language wrappers**:
   - Regenerate bindings and expose `standard_sections` (language-idiomatic casing: `standard_sections` in Python, `StandardSections` in Go, `standardSections` in Swift/Kotlin, `standard_sections` in C/C++) across `py/moq-rs`, `go/wrapper`, `swift/`, `kt/moq`, `cpp/moq`, and `c/moq` per `AGENTS.md` Cross-Package Sync.
3. **Verification**:
   - Add Rust `moq-ffi` and wrapper tests verifying: (a) a broadcast publishing `MoqJsonSnapshotProducer` / `MoqJsonStreamProducer` tracks plus `text`/`sync`/`thumbnail` sections and a custom `ext` section surfaces standard keys in `standard_sections` and custom keys in `sections`; (b) iterating `catalog.sections` and calling `set_section` on an ordinary `moq-mux` A/V broadcast (carrying `sync.clock`) succeeds without hitting `ReservedSection("sync")`.
   - Mark PR title with `!`, list the `MoqCatalog` field addition under `## Impact` for `MIGRATE.md`, and run `just test interop --all` and `just ci`.

Public API: breaking (`0.23` in-place `standard_sections` field added to `MoqCatalog` across `moq-ffi` and Python/Go/Swift/Kotlin/C++/C wrappers). Wire: none.

## Related

- [Classify exported Go error sentinels in IsAuth, IsShutdown, and RetryOf](/quest/0.22.0/go-error-sentinel-classification.md) - `0.22.0` Go error-helper bug fix
- [Polish FFI wrapper ergonomics, Swift macOS floor, and Python wheel coverage](/quest/0.22.x/ffi-wrapper-ergonomics-and-packaging.md) - sibling binding ergonomics work
- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - confirms `rs/libmoq` stays frozen
