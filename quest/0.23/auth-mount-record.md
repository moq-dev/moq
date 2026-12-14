# [S] Preserve every literal mount key in JS grants

## Goal

`@moq/auth`'s `GrantSchema` validates and retains a mount named `__proto__` just like Rust's string map, without mutating an object's prototype.

## Plan

Decided 2026-12-13 (afk, /quest-afk): track this for the breaking phase because `js/auth/api/index.api.md` exposes the concrete Zod record type.

- [The grant validation PR](https://github.com/moq-dev/moq/pull/11649) confirmed that Zod 4.6.7 skips this key before validating its value. Parsing `{ subscribe: [""], mounts: { ["__proto__"]: "/invalid" } }` succeeds with an empty mount map, as does a valid target.
- Check all own entries and preserve them safely, as Hang's rendition maps do. Keep the grant input and output as string maps and test both cases against Rust.

## Waiting

- Maintainer: Should JS grants preserve a literal `__proto__` mount at the cost of changing the exposed Zod record type?
  - Keep Zod's current behavior (Recommended) - No known operator needs this key, and Zod omits it safely. Retire this quest.
  - Preserve the mount - Validate every target like Rust even for this key, changing the public schema type in the breaking phase.
