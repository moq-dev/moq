# Migrating @moq/signals

How to update your code for each breaking change, newest first.

## 0.2 -> 0.22

### `@moq/signals/dom`, `@moq/signals/react`, and `@moq/signals/solid` are gone ([#8446](https://github.com/moq-dev/moq/pull/8446), [#9921](https://github.com/moq-dev/moq/pull/9921), [#9956](https://github.com/moq-dev/moq/pull/9956))

`@moq/signals` is framework-free: it has no subpath entrypoints and no React or Solid peer dependency.
Copy the adapter you used into your app (each is 20 to 50 lines built on `watch` and `peek`), or use any DOM or framework library. The MoQ Boy demo keeps a Solid copy in `demo/boy/src/ui/solid.ts`.

### A signal notifies on a change, however it was written ([#8942](https://github.com/moq-dev/moq/pull/8942))

- `Signal.update(fn)` no longer notifies when `fn` returns a value equal to the current one. A callback that changes the value in place and returns it becomes `mutate`: `s.update((list) => { list.push(x); return list; })` is `s.mutate((list) => list.push(x))`. To notify for an equal value on purpose, write `s.set(s.peek(), true)`.
- `update` and `mutate` lose their second (`notify`) parameter: drop the argument.
- `set(value, false)` is gone: the second parameter of `set` is now `force?: true`, and a silent write has no replacement. A subclass that overrides `set(value, notify?: boolean)` changes the parameter to `force?: true`.

### Effect helpers take one shape, without DOM types ([#10695](https://github.com/moq-dev/moq/pull/10695))

- `effect.race(a, b)` takes an array, like the free `race` and `Promise.race`: write `effect.race([a, b])`.
- `effect.subscribe(signal, fn)` is `effect.watch(signal, fn)`.
- `Once<T>` refuses a `T` that includes `undefined`, its pending value: use `null` or another sentinel.
- `effect.event(target, type, listener)` takes any `EventTargetLike` and types the event from the target's `on<type>` handler, else as its generic `Event`; `window`'s `"error"` is an `Event`, not an `ErrorEvent`. Read the target from `event.currentTarget` or a closure instead of `this`, and pass a function, not a `{ handleEvent }` object. The options are `EventOptions` (`capture`, `once`, `passive`, `signal`).
- `effect.animate`'s callback takes a `number`.

### Timers take a `Duration` ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295), [#8942](https://github.com/moq-dev/moq/pull/8942))

`effect.timer` and `effect.interval` take a `Duration` from `@moq/clock` instead of milliseconds, and run on the installed clock. Convert with `Duration.millis(250)`.

`effect.timeout(fn, duration)` is gone. Create the child effect yourself:

```ts
const child = new Effect(fn);
effect.timer(() => child.close(), duration);
effect.cleanup(() => child.close());
```

### `Getter` requires `watch` ([#9921](https://github.com/moq-dev/moq/pull/9921))

`Getter<T>` gains a required `watch(fn)`: it calls `fn` with the current value on a microtask, then on every change.
A hand-written `Getter` must add it; `getter()` still accepts a readable by shape.

### Effect cleanups run last-in, first-out ([#4889](https://github.com/moq-dev/moq/pull/4889))

An effect tears down its cleanups newest first, like `DisposableStack`.
A resource registered later, such as a nested `run` built on an earlier one, is now released before what it depends on.
Check any cleanup that relied on running after one registered later.

### `Signal.race` returns a `GetPromise` ([#4226](https://github.com/moq-dev/moq/pull/4226))

`Signal.race` releases its losing listeners and returns a `GetPromise` instead of a native `Promise`.
`await` and `.then()` still work; `.catch()` and `.finally()` do not, so wrap the `await` in `try`/`catch` instead.
Waiting begins when it is awaited or subscribed.

### Effect interval deadlines ([#6222](https://github.com/moq-dev/moq/pull/6222))

`effect.interval` arms its first period before returning and waits a full period
after a late callback. Each new period uses the clock installed when it arms,
rather than keeping one clock for the interval's lifetime. Close the effect before
restoring a manual clock if the interval should end with that clock's scope.
