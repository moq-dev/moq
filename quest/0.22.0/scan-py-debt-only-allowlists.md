# [S] Exempt pure error-mapping boundaries in sh/rs/scan.py so error-branch.allow tracks debt only

## Goal

Shrink `sh/rs/error-branch.allow` from 187 files / 1,222 hits down to genuine `debt:` rows only (0 permanent `edge:`, `wire:`, `api:`, or `test:` rows) by teaching `sh/rs/scan.py` to recognize pure error-conversion impls and narrowly scoped auditable inline boundary markers, while staying fail-closed on every new unannotated control-flow branch on an `*Error` variant.

Non-goals:
- Refactoring existing `debt:` error-variant control-flow branches in Rust crates (handled by [rs-ratchet-burndown](/quest/0.24/rs-ratchet-burndown/README.md) after `0.23` cutovers).
- Weakening `sh/rs/scan.py` to silently ignore error-variant matching in library control flow or allowing inline markers for `debt:`.
- Removing `sh/rs/tokio-sync.allow`, `sh/rs/version-branch.allow`, or `sh/rs/size-of.allow`.

## Plan

Decided 2026-12-30 (maintainer, 24h PR audit `/quest-plan`):
- ✅ Teach `sh/rs/scan.py` to exempt pure error-mapping boundaries (`From` impls and auditable inline boundary markers) so `sh/rs/error-branch.allow` tracks `debt:` only, and trim [rs-ratchet-burndown](/quest/0.24/rs-ratchet-burndown/README.md) accordingly (rejected: keeping all 105 non-debt files / 847 hits in a central exact-count allowlist; reverting `#15030`'s ratchets until after `0.23`).

Today 105 of 187 files (847 of 1,222 hits, 69%) in `sh/rs/error-branch.allow` are labeled `edge:` (55 / 486), `wire:` (15 / 287), `api:` (28 / 61), or `test:` (7 / 13). Two of those `wire:` rows also hold real `debt:` predicates/branches (`rs/moq-net/src/error.rs` at `sh/rs/error-branch.allow:100` with `retry`/`closing`/`transient`, and `rs/moq-net/src/ietf/publisher/subscribe.rs` at `sh/rs/error-branch.allow:107` with `GoingAway`). Because `sh/rs/scan.py` enforces exact per-file counts on every row, routine FFI/HTTP/wire edits churn the central allowlist without improving protocol hygiene.

### Steps

1. **Exempt pure error-conversion trait impls mechanically in `sh/rs/scan.py`**:
   - Alongside `Display` / `Debug` in `sh/rs/scan.py:265-274` (`PRINT`), exempt `impl ... From<...> for ...` and `impl ... TryFrom<...> for ...` blocks where the target type is an error, HTTP status, FFI status/code, or wire code conversion (verify against existing `edge:` and `wire:` rows so no control-flow `debt:` impl is accidentally exempted).
2. **Add a narrowly scoped, auditable inline boundary marker for remaining non-`From` `edge:`/`wire:`/`api:`/`test:` sites**:
   - Support an explicit inline comment syntax scoped to a single `match` / `if let` / `let` / `matches!` expression or a single pure mapping function (never a whole `impl Error` block, so adding a new `fn is_closed(&self)` inside `impl Error` still fails closed): `// scan:allow(error-branch, edge|wire|api|test): <reason>` (matching `#[expect(...)]` discipline).
     - Refuse `debt` as an inline kind (all debt stays in `sh/rs/error-branch.allow` so it remains centrally visible and ratcheted downward).
     - Refuse inline markers without a non-empty reason.
     - Fail closed on stale/unused inline markers (just as exact counts fail on stale allowlist rows) so dead annotations get deleted when the code changes.
3. **Migrate pure non-debt sites out of `sh/rs/error-branch.allow` and split mixed `wire:` + `debt:` rows**:
   - Annotate only the non-`From` `edge:`/`wire:`/`api:`/`test:` functions or expressions that the mechanical `From`/`TryFrom` rule does not already cover (for example, marking individual C-code mapping functions in `rs/libmoq/src/error.rs` rather than the whole `impl`).
   - Split the two mixed `wire:` rows (`rs/moq-net/src/error.rs` and `rs/moq-net/src/ietf/publisher/subscribe.rs`) honestly: exempt only their genuine wire-code mappings via `From`/inline `wire` markers, and keep their `debt:` predicates/branches (`retry`/`closing`/`transient`, `GoingAway`) in `sh/rs/error-branch.allow` as `debt:` rows so zero debt is hidden.
   - Run `python3 sh/rs/scan.py --write` and verify `sh/rs/error-branch.allow` contains **only** `debt:` rows (<=84 `debt:` files on the `#15030` baseline: the 82 existing `debt:` files plus the 2 split mixed `wire:` files, with zero `edge:`/`wire:`/`api:`/`test:` rows). Update `RATCHETS["error-branch"].header` in `sh/rs/scan.py` to document the debt-only allowlist and inline boundary marker syntax.
4. **Tests & negative controls (`sh/rs/scan.test.py`)**:
   - Add positive tests for `impl From<...> for MyError`, valid expression- and function-scoped `// scan:allow(error-branch, edge|wire|api|test): ...` annotations, and `debt:` rows still ratcheting tightly.
   - Add negative-control tests proving that: (a) an unannotated `match err { FooError::Bar => ... }` fails, (b) a marker placed on a whole `impl` block is rejected (and adding a new unannotated `fn` inside `impl Error` fails), (c) `// scan:allow(error-branch, debt): ...` is rejected, (d) a missing reason is rejected, and (e) an unused/stale `scan:allow` marker fails.

### Verification

- `python3 sh/rs/scan.py` and `python3 sh/rs/scan.test.py`
- Confirm `grep -E ' (edge|wire|api|test):' sh/rs/error-branch.allow` returns empty
- `just check` and `just ci`

Public API: none. Wire: none.

## Related

- [Turn recurring Rust AGENTS.md prose rules into sh/rs/scan.py ratchets](https://github.com/moq-dev/moq/pull/15030) - introduced the counted `sh/rs/error-branch.allow` ratchet
- [#15032](https://github.com/moq-dev/moq/issues/15032) - tracks burning down the surviving `debt:` rows
- [Verify Rust ratchet allowlists are free of actionable debt](/quest/0.24/rs-ratchet-burndown/README.md) - consumes the debt-only `sh/rs/error-branch.allow` in `0.24`
