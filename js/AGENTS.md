Run recipes via `just js <recipe>`. Generic TS rules live in `quest context ts`.
Read `signals/src/index.ts` before touching reactive code.

# Components & Checks

- `watch`/`publish` components expose read-only `in`, `readonly out: Readonlys<XOutput> = this.#out` (each `XOutput` field a `Getter`), and writable `Signal` knobs (`T | Signal<T>` in props), with private `Effect` and `close()` handle (`<moq-watch>`/`<moq-publish>` elements expose `signals`).
- Custom elements use no framework; invalid attribute values throw instead of defaulting, and unit attributes require units (`delay="100ms"`).
- Entrypoints give a `@module` block and re-export public deps under namespaces (`Net`, `Signals`, `Hang`). Delete superseded exports in `breaking`; never hide dead APIs with `@internal`.
- Only browser performance counts (small node/bun-only regressions are acceptable). `<moq-watch>` renders black in background tabs unless `visible="always"`.
