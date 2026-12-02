# [XS] Mark extensible MSF and Hang catalog enums #[non_exhaustive]

## Goal

`moq_msf::Packaging`, `moq_msf::Role`, and `hang::catalog::Container` are marked `#[non_exhaustive]` before `0.22.0` publishes so future named wire-registry variants can be added without a semver-breaking Rust release.

Non-goals: adding new enum variants (such as `Packaging::Mpeg2ts`, owned by [ts-passthrough-msfts](/quest/m2/ts-passthrough-msfts.md)) or changing JSON/wire formats.

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10208](https://github.com/moq-dev/moq/issues/10208)):
- ✅ Place in `m2` before `0.22.0` publishes (rejected: leaving exhaustive and deferring past `0.22.0`): all three enums already carry `Unknown(String)` variants for wire extensibility, and `hang::catalog::{VideoCodec, AudioCodec, AudioCodecKind}` are already `#[non_exhaustive]`; adding the attribute or any new named variant after `0.22.0` breaks downstream exhaustive `match`es.

Implementation guidance:
- Add `#[non_exhaustive]` to `moq_msf::Packaging` and `moq_msf::Role` (`rs/moq-msf/src/lib.rs`) and `hang::catalog::Container` (`rs/hang/src/catalog/container.rs`).
- Update any cross-crate matches in the workspace that lack a wildcard arm.

Public API: breaking (`!`) Rust API fence on `moq_msf::Packaging`, `moq_msf::Role`, and `hang::catalog::Container`. Wire: none.

## Closes

- [#10208](https://github.com/moq-dev/moq/issues/10208)

## Related

- [MPEG-TS passthrough carries raw 188-byte packets and converges with MSFTS](/quest/m2/ts-passthrough-msfts.md) - adds `Packaging::Mpeg2ts`
