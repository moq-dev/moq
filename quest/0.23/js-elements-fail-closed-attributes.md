# [S] Fail closed on invalid boolean and delay attributes in @moq/watch and @moq/publish

## Goal

Enforce `js/AGENTS.md`'s fail-closed attribute contract consistently across `<moq-watch>` and `<moq-publish>` by fixing two silent-misinterpretation traps:

1. **Permissive boolean parsing (`js/watch/src/element.ts`, `js/publish/src/element.ts`)**: `parseBoolean` currently returns `normalized !== "false" && normalized !== "0"`, so typos and common spellings like `muted="no"`, `muted="off"`, `paused="flase"`, `follow="no"`, and `stats="off"` silently evaluate to `true` instead of throwing and suspending the element via `#invalid`.
2. **Attribute-order-dependent delay conflict (`js/watch/src/element.ts`)**: `#setDelayAttributes` only checks `!isAutoDelay(delay)` when the mutated attribute is `delay-min` or `delay-max`, not when `delay` is mutated. As a result, `<moq-watch delay-min="100ms" delay="200ms">` silently ignores `delay-min` while `<moq-watch delay="200ms" delay-min="100ms">` throws.

Non-goals: adding new attributes to `<moq-watch>`, `<moq-sync>`, or `<moq-publish>`, or changing imperative property ordering for `el.catalog` before `el.catalogFormat = "manual"` (which is a legitimate DOM setup sequence).

## Plan

Decided 2026-12-28 (afk, /quest-afk):

- ✅ Accept `""` (bare presence), exact attribute name case-insensitively (e.g. `muted="muted"`, standard HTML/React serialization), `"true"`, and `"1"` as `true`; accept `"false"` and `"0"` as `false` (all trimmed, case-insensitive); throw `invalidAttribute(...)` on every other value (e.g. `"no"`, `"off"`, `"yes"`, `"flase"`) so `#invalid` suspends the element until corrected (rejected: accepting `"yes"`/`"no"`/`"on"`/`"off"` synonyms, which diverges from every other attribute parser in `@moq/watch` and `@moq/publish`; rejecting `muted="muted"`, which breaks standard HTML/JSX boolean serialization).
- ✅ Make `#setDelayAttributes` in `<moq-watch>` reject author-written `delay-min` or `delay-max` whenever `delay` is not `"auto"` regardless of which of the three attributes changed last, while tracking element-reflected bounds in `#reflect` so switching `delay` via `setAttribute("delay", "instant")` / `setAttribute("delay", "200ms")` after `el.delay = { min, max }` still clears the element's own reflected `delay-min`/`delay-max` attributes cleanly (and programmatic `el.delay = Duration.millis(200)` / `"instant"` always clears bounds via `#reconcile`). Note that switching `delay` away from `"auto"` via `setAttribute` while page-authored `delay-min`/`delay-max` attributes are still set is an intentional `0.23` break (`js/watch/src/element.test.ts:145-153` updates accordingly; callers remove the bound attributes first or assign `el.delay`) (rejected: silently ignoring `delay-min`/`delay-max` when `delay` is parsed second in HTML; rejecting element-reflected bounds from `el.delay = { min, max }` on a subsequent `setAttribute("delay", "instant")`).

Steps:

1. **Fail-closed boolean attribute parsing (`js/watch/src/element.ts`, `js/publish/src/element.ts`)**:
   - Update `parseBoolean(name, value, defaultValue)` in `js/watch/src/element.ts` (used by `paused`, `muted`, `follow`) and `parseBoolean(name, value)` in `js/publish/src/element.ts` (used by `muted`, `stats`):
     - `value === null` -> `defaultValue` (or `false` in `<moq-publish>`).
     - `normalized = value.trim().toLowerCase()`:
       - `""`, `name`, `"true"`, `"1"` -> `true`
       - `"false"`, `"0"` -> `false`
       - anything else -> `throw invalidAttribute(name, value, '"" (present), "true", "false", "1", or "0"')`.
   - Verify `attributeChangedCallback` routes the thrown error through `#invalid` / suspension identically to `mode`, `volume`, `speed`, and `source`.
2. **Symmetric delay conflict validation (`js/watch/src/element.ts`)**:
   - Track the bound values written by `#reflect("delay-min", ...)` and `#reflect("delay-max", ...)` (clearing each recorded reflected value when `attributeChangedCallback` observes a page-authored change or removal).
   - In `#setDelayAttributes(name)`, replace the `name === "delay-min" || name === "delay-max"` guard with a symmetric check: whenever `!isAutoDelay(delay)` and either `delay-min` or `delay-max` is present and not equal to an element-reflected bound (or whenever `name === "delay-min" || name === "delay-max"` was just set with a non-null value), throw `new Error('only when delay is "auto"')` so `#invalid` tracks the conflict until either `delay` returns to `"auto"` or the page removes the conflicting bound attributes. When `name === "delay"` switches away from `"auto"` and any present `delay-min`/`delay-max` attributes were only reflected by `el.delay = { min, max }`, allow the change and let `#acceptDelay()` / `#reconcile()` remove the reflected bounds.
   - Verify programmatic `el.delay = Duration.millis(200)` and `el.delay = "instant"` still clear `delay-min`/`delay-max` cleanly via `#acceptDelay()` / `#reconcile()` without triggering a false conflict.
3. **Tests & docs (`js/watch/src/element.test.ts`, `js/publish/src/element.test.ts`, `js/watch/MIGRATE.md`, `js/publish/MIGRATE.md`)**:
   - Add tests verifying valid boolean values (`""`, attribute name, `"true"`, `"TRUE"`, `"1"`, `"false"`, `"0"`) and rejection + `#invalid` recovery for `"no"`, `"off"`, `"yes"`, `"flase"` on all boolean attributes of `<moq-watch>` and `<moq-publish>`.
   - Update `js/watch/src/element.test.ts:145-153` and add attribute-order tests covering: (a) reflected bounds from `el.delay = { min, max }` clearing cleanly on `setAttribute("delay", "instant")`, (b) author-written `<moq-watch delay-min="100ms" delay="200ms">` and `<moq-watch delay="200ms" delay-min="100ms">` (and `delay="instant"` equivalents) rejecting identically with `'only when delay is "auto"'` and recovering once the conflict is removed.
   - Audit all in-repo demos/docs (`demo/`, `doc/`) to ensure no HTML markup passes invalid boolean strings or conflicting delay attributes.
4. **Verification**:
   - Mark PR title `!` and document breaking attribute-parsing validation in PR `## Impact` (for `MIGRATE.md`).
   - Run `just js check`, `just js test`, and `just ci`.

Public API: breaking in `@moq/watch` and `@moq/publish` web components (previously accepted invalid boolean attribute values like `"no"`/`"off"` and attribute-order-dependent `delay` + `delay-min`/`delay-max` markup now throw and suspend the element). Wire: none.

## Related

- [Make @moq/net ConnectProps and ConnectionProps mutually exclusive](/quest/0.23/js-net-strict-connection-props.md) - sibling TypeScript/JS fail-closed API quest
