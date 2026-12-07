# Migrating @moq/msf

How to update your code for each breaking change, newest first.

## 0.3 -> 0.22

### `decode` refuses a catalog over 32 MiB ([#10101](https://github.com/moq-dev/moq/pull/10101))

`decode` (and so `fetch`) throws for a serialized catalog over 32 MiB (33554432 bytes), before parsing it, and for one whose tracks' resolved `initData` sums past 32 MiB of UTF-8 (a shared `initRef` entry counts once per track that uses it), matching `moq-msf`.
0.3 had neither limit, so such a catalog that used to decode now fails. Bring existing catalogs within both limits before upgrading readers.

### `decode` and `encode` refuse a malformed catalog ([#6773](https://github.com/moq-dev/moq/pull/6773), [#6863](https://github.com/moq-dev/moq/pull/6863))

`decode` now refuses what `moq-msf` refuses, where it used to leave `initData` unset or keep the last copy: an `initRef` naming a missing entry or a non-`inline` (such as `url`) entry, a track whose `initData` and `initRef` disagree, a repeated `initDataList` id, a JSON object repeating a key, malformed Unicode, and a negative `jitter` or `delay`.
It no longer logs the rejected catalog with `console.warn`; catch the error to log it yourself.
`encode` validates the catalog with `CatalogSchema` first and throws for one `decode` would refuse.
Fix any publisher that writes such a catalog, and resolve a `url` init entry yourself before handing the catalog to `decode`.

### Schemas are `zod/mini` types ([#7601](https://github.com/moq-dev/moq/pull/7601))

The exported schemas are built from `zod/mini` instead of `@zod/mini`, and the `@zod/mini` dependency is gone. Compose them with `import * as z from "zod/mini"`.

### `CatalogSchema` keeps prototype-named extension members ([#7860](https://github.com/moq-dev/moq/pull/7860))

`CatalogSchema.parse` preserves own `__proto__`, `constructor`, and `toString` members in `ext`, matching `decode`.
The parsed extension map now has a null prototype; inspect it with `Object.hasOwn` and `Object.entries`.

### `Track.stalled` is removed ([#4915](https://github.com/moq-dev/moq/pull/4915))

The non-standard `stalled` track field is gone and no longer read or written.
Drop it from any track you build.
