The `/js` Bun workspace (`just js <recipe>`). Read `js/signals/src/index.ts` before touching reactive code.

- `Effect` reruns wait for previous `effect.spawn` tasks to settle, so register `effect.cleanup` unconditionally and prefer scoped helpers (`effect.interval`, `timer`, `event`, `watch`, `effect.race`) over raw timers/listeners.
- `watch`/`publish` components expose read-only `in`, `readonly out: Readonlys<XOutput> = this.#out`, and writable `Signal` knobs (`T | Signal<T>` in props), with private `Effect` and `close()`.
- Custom elements use no framework; invalid attribute values throw instead of defaulting, and unit attributes require units (`delay="100ms"`).
- Entrypoints re-export public deps under namespaces (`Net`, `Signals`, `Hang`). Hide deprecated exports with `@internal` or drop them.
- Only browser performance counts. `<moq-watch>` renders black in background tabs unless `visible="always"`.
