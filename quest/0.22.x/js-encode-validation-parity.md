# [S] Refuse invalid catalogs and grants on encode in JS (parity with Rust)

## Goal

`@moq/hang` catalog `encode()` and `@moq/auth` `GrantSchema` refuse malformed rendition configs and invalid `root`/`mounts` paths on encode, matching Rust's catalog and grant validation from [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) while preserving unknown catalog root sections.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11023](https://github.com/moq-dev/moq/issues/11023)):
- ✅ Plan in `0.22.x-later` waiting on [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) to maintain Rust/JS parity per `AGENTS.md` (rejected: closing and relying on decoder rejection alone).

Implementation guidance:
- **`@moq/hang` (`js/hang/src/catalog/root.ts:203-218`)**: `encode(root)` currently only calls `checkRenditions(root)` (duplicate rendition IDs) and skips per-entry schema constraints that `RootSchema` enforces on decode (such as equirectangular `fov` in `(0, 360]`, ambisonic square channel counts `>= 4`, non-zero dimensions/sampleRate/channels). Validate every known rendition entry on encode (via `RootSchema` or shared entry checks matching Rust's `Entry::check()`) while keeping `RootSchema`'s `looseObject` preservation of unknown app root sections (pinned by `js/hang/src/catalog/root.test.ts:21-26`).
- **`@moq/auth` (`js/auth/src/contract.ts:264-266`)**: Validate `GrantSchema`'s `root` and `mounts` keys and values against exact `moq-net::Path` rules (`js/auth/src/path.ts` `validate`/`signable` and `Path.from` semantics: no empty segments, no leading/trailing slashes, no invalid backslashes, no lone surrogates, within `MAX_PARTS`/`MAX_BYTES`; literal `*` in a segment remains valid to match Rust `moq_net::Path::new` and JS `Path.from`), matching PR `#11003`.
- Add cross-checked unit tests for both `@moq/hang` and `@moq/auth` covering every invalid case rejected on decode and confirming valid unknown catalog sections pass through unchanged.

Public API: behavior tightening only (no TypeScript signature break). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#11003](https://github.com/moq-dev/moq/pull/11003) lands the matching Rust catalog and grant encode checks (`hang` and `moq-auth`). Check it merged into `main`, then delete this item.

## Closes

- [#11023](https://github.com/moq-dev/moq/issues/11023)
