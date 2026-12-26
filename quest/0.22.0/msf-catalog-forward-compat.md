# [S] Harden MSF initDataList and version forward compatibility

## Goal

Prevent future additive MSF catalog extensions from breaking deployed Rust (`rs/moq-msf`) and JS (`@moq/msf`) readers by making `data` optional on non-`"inline"` `initDataList` entries (so a future MSF catalog listing an external/track/URL `initDataList` entry alongside inline entries does not fail decoding of the entire catalog) and settling how both implementations validate unknown future MSF `version` strings and unsupported `initRef` targets.

Non-goals: changing `hang` or `mpegts` catalog validation rules (those follow `drafts/draft-lcurley-moq-hang.md` and `drafts/draft-lcurley-moq-mpegts.md`), changing CMAF/LOC media payload framing, or breaking existing `moq-msf` catalog JSON layouts.

## Plan

### Verified root cause

- `rs/moq-msf/src/lib.rs:804-815` defines `struct InitData { id: String, #[serde(rename = "type")] kind: String, data: Arc<str> }`, and `js/msf/src/catalog.ts:154-158` defines `InitDataSchema = z.object({ id: z.string(), type: z.string(), data: z.string() })`.
- When a future MSF draft adds another `initDataList` entry `type` (for example `"url"` or `"track"`, carrying a URL or track reference without a `data` member), both decoders fail deserialization of the entire catalog even if no track the reader subscribes to references that entry.
- In addition, `WireVersion` (`rs/moq-msf/src/lib.rs:795-801`, `js/msf/src/catalog.ts:165`) accepts `1` or *any* arbitrary string (such as `"2.0"` or `"draft-99"`) while rejecting numeric `2`, risking silent misinterpretation on breaking future MSF versions, and unknown per-track members are stripped on round-trip by `Track` / `WireTrackSchema`.

### Implementation steps

1. **Make `InitData.data` optional for non-`"inline"` entries in `rs/moq-msf` and `js/msf` together**:
   - Change `InitData.data` to `Option<Arc<str>>` in `rs/moq-msf/src/lib.rs:812` (`#[serde(default)]`) and `z.optional(z.string())` in `js/msf/src/catalog.ts:157`.
   - During `initDataList` validation, resolved-size accounting (`rs/moq-msf/src/lib.rs:640-656`, `js/msf/src/catalog.ts:300-325`), and `initRef` resolution (`rs/moq-msf/src/lib.rs:660-700`, `js/msf/src/catalog.ts:327-350`), require `data` to be present only when `entry.type === "inline"` (still rejecting `"inline"` entries missing `data`), while allowing unreferenced entries of unknown `type` without `data` to pass decode.
   - Apply the maintainer's `## Waiting` choice for MSF version-string gating and unsupported-`initRef` track handling symmetrically across both crates/packages.
2. **Tests and verification**:
   - Add unit tests in `rs/moq-msf` and `js/msf` covering catalogs with an unreferenced non-`"inline"` `initDataList` entry (no `data` field) alongside valid inline tracks, missing `data` on an `"inline"` entry (still refused), and the selected version-string policy.
   - Run `just check` and `just api-diff --deny` (patch-safe under `phase = "additive"`).

Public API: none (patch-safe decode relaxation in `0.22.0`). Wire: none (accepts additive future `initDataList` entries without changing emitted JSON).

## Waiting

- Maintainer: How should `rs/moq-msf` and `@moq/msf` handle unknown future MSF `version` strings and tracks referencing an unsupported `initDataList` entry `type`?
  1. Draft-prefix version gate + strict referenced initRef (Recommended) - accept numeric `1` and `"draft-*"` strings while rejecting unknown non-draft major versions (such as `"2"` / `"2.0"`), and keep rejecting a catalog when a track's `initRef` points to an unsupported `initData.type` (only unreferenced non-inline `initDataList` entries are tolerated).
  2. Strict version allowlist - accept only the explicit known versions (`1`, `"draft-00"`, `"draft-01"`, `"draft-02"`) and reject newer unknown versions, while tolerating unreferenced non-inline `initDataList` entries.
  3. Permissive versions + skip unsupported tracks - keep current permissive string version acceptance and isolate tracks with unsupported `initData.type` by skipping those tracks rather than failing the whole catalog.

## Related

- [Support finished tracks in catalogs](/quest/0.23/catalog-finished-tracks.md) - sibling catalog schema evolution work
- [Audit interop test coverage](/quest/0.24/audit-interop.md) - cross-language catalog/wire compatibility verification
