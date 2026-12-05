# [M] Align browser and app APIs across @moq/watch, @moq/publish, and @moq/room

## Goal

Align custom-element teardown, controls nesting, visibility attributes, source/encoder state shapes, and `@moq/room` naming across `@moq/watch`, `@moq/publish`, and `@moq/room` before `0.22.0` freezes them.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ land browser and app alignments in `m2` alongside the core JS fixes (rejected: deferring `watch`/`publish`/`room` alignments to `m3`). Keeps `@moq/watch`'s `toHang` and `Msf` re-export untouched per [watch-reexport-msf](/quest/m3/watch-reexport-msf.md) (decided 2026-12-01).

Scope:

1. **`<moq-watch>` and `<moq-publish>` (`js/watch/src/element.ts`, `js/publish/src/element.ts`):**
   - Add `.close()` on both `<moq-watch>` and `<moq-publish>` for explicit teardown parity with their underlying classes.
   - Nest `MoqPublish.controls` by role matching `MoqWatch.controls` (AGENTS.md: nest related fields under their shared role).
   - Resolve the `<moq-watch visible="20%">` vs `<moq-publish invisible>` attribute polarity clash onto one consistent visibility convention.
   - Delete pre-`0.22.0` legacy error shims (`reload`, `announced`, `buffer`).
2. **`@moq/publish` (`js/publish`):**
   - Unify `Source.Camera`, `Source.Microphone`, and `Source.File` onto `Source.Screen`'s `out.state` discriminated union shape.
   - Align `Audio.Encoder` with `Video.Encoder`'s `config` signal.
3. **`@moq/room` (`js/room`):**
   - Align constructor and state surface onto `in`/`out` conventions used across `@moq/watch` and `@moq/publish`.
   - Take `origin` instead of `Moq.Connection`.
   - Expose `Member.player`.
   - Rename `Chat.Publisher` / `Chat.Subscriber` to `Chat.Producer` / `Chat.Consumer` (matching Rust/JS MoQ naming).

Also check `@moq/hang`'s root vs subpath export layout (`Catalog`/`Container` vs `cmaf`) and time units (`wallClockTime()` returning `Date` / raw `U53` ms in `Catalog`) and align any glaring inconsistencies with `@moq/clock`. Regenerate `api/index.api.md` for every touched package and update `demo/` / `doc/` callers.

Public API: breaking in `@moq/watch`, `@moq/publish`, `@moq/room`, and any `@moq/hang` catalog time/export cleanup (list every migration in `## Impact`). Wire: none.
