# [S] Report unsupported status when a catalog skips every entry

## Goal

Transition `@moq/watch`'s `Broadcast.out.status` to `"unsupported"` when a parsed catalog contains skipped future-version entries (`Catalog.skipped(root)`) and zero remaining readable entries across all catalog sections, while keeping intentionally empty catalogs (`skipped === undefined`) and partially skipped catalogs playing as today; align `rs/moq-watch`'s unplayable diagnostic when all catalog entries were skipped by `hang::catalog::Skipped`.

Non-goals: backporting `0.23` rendition presentation windows (`moq-hang-05`) onto `0.22` (`#15216` is already closed as expected `0.22`-vs-`0.23` skew); changing `Catalog.RootSchema` or `hang::Catalog` parsing rules; public API or wire changes.

## Plan

Spun off 2027-01-01 from closed [#15216](https://github.com/moq-dev/moq/issues/15216) (maintainer decision): plan `[S]` in `quest/0.23/` so future-version all-skipped catalogs surface `"unsupported"` instead of silently looking like a `"live"` broadcast with no media (rejected: keeping only `console.warn` for all-skipped catalogs; adding a new status variant beyond `"unsupported"`).

### Verified evidence

- `js/hang/src/catalog/section.ts:6, 45-64`: `SKIPPED` (`WeakMap`) records skipped entry IDs and their `version` per parsed section map.
- `js/hang/src/catalog/root.ts:261-275`: `Catalog.skipped(root)` reads `SKIPPED` across all 7 sections (`video.renditions`, `audio.renditions`, `text.renditions`, `thumbnail.renditions`, `json.tracks`, `binary.tracks`, `include`) and returns `{ version, ...sections }` or `undefined` if nothing was skipped.
- `js/watch/src/broadcast.ts:917-923, 1022-1033, 1263-1267`: `BroadcastReader.#runCatalog` handles both `format === "manual"` and fetched catalogs; it currently sets `status = "unsupported"` only on thrown `Catalog.UnsupportedVersion` (root `version` too new), while `warnSkipped(name, root)` only calls `console.warn` and still sets `#progress` to `"live"` even when every entry in the catalog was skipped.
- `rs/hang/src/catalog/skipped.rs:14-48` and `rs/moq-watch/src/media.rs:293-298`: Rust `hang::Catalog` mirrors `Skipped`, while `rs/moq-watch` has `Status::{Offline, Online, Ended, Failed(Error)}` (`rs/moq-watch/src/player.rs:181-192`) and currently fails with a generic `Unplayable("the catalog contains no playable audio or video renditions")` when nothing played.

### Implementation steps

1. **`@moq/watch` (`js/watch/src/broadcast.ts`):**
   - Add a helper (e.g. `hasReadableEntries(root: Catalog.Root)`) checking all 7 catalog sections (`video?.renditions`, `audio?.renditions`, `text?.renditions`, `thumbnail?.renditions`, `json?.tracks`, `binary?.tracks`, `include`) for at least one non-empty entry.
   - In `BroadcastReader.#runCatalog` for both `format === "manual"` (`js/watch/src/broadcast.ts:915-925`) and fetched catalogs (`:1020-1033`), evaluate `Catalog.skipped(root)` on the parsed `Catalog.Root` (before `filterCatalog` shallow-copies section maps, since `SKIPPED` is a `WeakMap` keyed by parsed map identity):
     - If `skipped !== undefined` and `!hasReadableEntries(root)`, warn and set `#progress` to `"unsupported"` (resulting in `Broadcast.out.status === "unsupported"`). If a later catalog update on the same live broadcast introduces a readable entry (or clears skipped entries), transition back to `"live"` cleanly.
     - If `skipped !== undefined` and at least one readable entry remains, keep `#progress = "live"` and log `warnSkipped` as today.
     - If `skipped === undefined` (including an intentionally empty catalog), keep existing behavior (never `"unsupported"`).
2. **`rs/moq-watch` parity check:**
   - Check whether `rs/moq-watch` receives `hang::catalog::Skipped` from `moq_mux::catalog::Consumer` (`rs/moq-watch/src/media.rs`); if the parsed catalog has non-empty `skipped` and zero readable renditions/entries, ensure `Error::Unplayable` (or `Event::Failure`) reports the required `moq-hang` draft version (`skipped.version()`) instead of only saying "no playable audio or video renditions", without changing `moq_watch::Status` enum variants or public API.
3. **Verification:**
   - Add deterministic unit tests in `js/watch` (covering both fetched and `"manual"` catalogs) for:
     - All-skipped catalog (e.g. only future-version audio/video/text/include entries) -> `Broadcast.out.status === "unsupported"`.
     - Partially skipped catalog (at least one readable entry alongside skipped entries) -> `Broadcast.out.status === "live"` with warning.
     - Intentionally empty catalog (`skipped === undefined`) -> not `"unsupported"`.
     - Live update transitioning from all-skipped (`"unsupported"`) to readable (`"live"`) and vice versa.
   - Add a matching Rust unit test in `rs/moq-watch` if `rs/moq-watch` is updated.
   - Run `just js fast watch`, `just rs fast moq-watch` (if touched), and `just ci`.

Public API: none. Wire: none.

## Related

- [#15216](https://github.com/moq-dev/moq/issues/15216) - closed `0.22`-vs-`0.23` version-skew report that surfaced this all-skipped catalog UX gap
