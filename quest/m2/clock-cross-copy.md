# [S] Make @moq/clock types interoperate across duplicate package copies

## Goal

`Duration`, `Instant`, and `Wall` from two independently loaded copies of `@moq/clock` compare, compute, type-check, and pass runtime validation in `@moq/qmux` and `@moq/net` identically to same-copy instances before `0.1.0` freezes the package's symbol protocol and `.d.ts` shape.

Non-goals: changing unit conversions, arithmetic semantics, or Rust `moq-clock` types.

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10204](https://github.com/moq-dev/moq/issues/10204)):
- ✅ Place in `m2` before `0.22.0` publishes `@moq/clock` `0.1.0` (rejected: shipping `0.1.0` as-is and leaving [#10204](https://github.com/moq-dev/moq/issues/10204) open): a `0.1.1` patch cannot fix `0.1.0 <-> 0.1.1` dual-copy interop or replace a nominal `private` `.d.ts` brand without breaking.
- ✅ Use `Symbol.for("@moq/clock/...")` for the internal runtime fields and kind tag checked by static `is()` type guards (replacing raw `instanceof Duration` in `@moq/qmux` and `@moq/net`), and separate the runtime registry key from the public `.d.ts` brand: replace `declare private readonly kind` with a shared declaration key (such as a well-known symbol like `readonly [Symbol.toStringTag]: "Duration"` / `"Instant"` / `"Wall"`, since two packages' emitted `unique symbol` declarations remain nominally distinct in TypeScript even when backed by `Symbol.for` at runtime) so two distinct installed package copies are structurally compatible while still rejecting plain numbers and objects at compile time (rejected: exposing plain public readonly `secs`/`nanos` fields and duck-typing).

Implementation guidance:
- In `js/clock/src/types.ts`, keep `VALUE`, `NANOS`, and the runtime kind discriminator on internal `Symbol.for("@moq/clock/...")` keys, expose static `Duration.is`, `Instant.is`, and `Wall.is` runtime guards, and check that `toEqual` in Bun/Vitest still compares instances by value.
- Replace nominal `declare private readonly kind` (and check `private constructor` impact on assignability between two distinct package `.d.ts` copies) with a shared declaration key such as a well-known symbol (e.g. `readonly [Symbol.toStringTag]: "Duration"` / `"Instant"` / `"Wall"`) rather than an emitted `unique symbol` declaration, so TypeScript accepts values across two separately versioned/installed `@moq/clock` package IDs while still rejecting plain numbers and objects.
- Replace `instanceof Duration` checks in `js/qmux/src/session.ts` and `js/net/src/window.ts` (and audit the rest of `js/` for `instanceof Duration | Instant | Wall`) with the cross-copy `is()` guards.
- Add a cross-copy runtime test (loading two copies of `@moq/clock` and checking `eq`, `cmp` antisymmetry, `add`, `@moq/qmux` `Session`, and `@moq/net` live range validation) and a TypeScript `.d.ts` assignability test across two distinct TypeScript package IDs (separate `package.json` copies).

Public API: breaking (`.d.ts` brand shape and new static `is()` guards on `Duration`, `Instant`, `Wall` before `0.1.0` publishes). Wire: none.

## Closes

- [#10204](https://github.com/moq-dev/moq/issues/10204)
