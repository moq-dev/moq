# @moq/signals

Reactive signals with explicit tracking.
No magic or footguns.

## Usage

```sh
bun add @moq/signals
```

### Signal

A `Signal` holds a reactive value.

```ts
import { Signal } from "@moq/signals";

const count = new Signal(0);

count.peek();      // 0
count.set(1);     // notifies subscribers
count.update(n => n + 1); // update via function

const dispose = count.subscribe(n => console.log(n)); // subscribe to changes manually
```

Updates are batched, coalescing multiple updates into a single microtask.
The old and new values are then compared to avoid unnecessary wakeups: plain objects and arrays by their keys, length, and contents, everything else like a `Set` would (class instances by identity except the clock's immutable values, which compare by value; `NaN` equal to itself).
`update` compares the same way, so return a new value rather than changing the old one in place.
Change it in place with `mutate(fn)` instead, which always notifies, and pass `set(value, true)` to notify for an equal value, such as a repeated command.

### Effect

An `Effect` is a reactive scope.
It re-runs whenever a tracked signal changes.

```ts
import { Signal, Effect } from "@moq/signals";

const name = new Signal("world");

const effect = new Effect((effect) => {
  const value = effect.get(name); // read AND track
  console.log(`Hello, ${value}!`);
});

name.set("signals"); // effect reruns: "Hello, signals!"

effect.close(); // cleanup
```

The key difference from other libraries: **`effect.get(signal)` is what subscribes**.
If you just want to read without tracking, use `signal.peek()` directly.

### Computed

A `Computed` is a read-only signal derived from other signals.
The compute function reads its dependencies with `effect.get(...)`, exactly like an effect.

```ts
import { Signal, Computed } from "@moq/signals";

const first = new Signal("Ada");
const last = new Signal("Lovelace");

const full = new Computed((effect) => `${effect.get(first)} ${effect.get(last)}`);

full.peek(); // undefined until the first run completes
```

Like every signal, updates are **asynchronous**: the value is `undefined` until the first run completes (and after `close()`), and recomputes propagate on a microtask, coalesced and equality-filtered.
Read a computed inside an effect and handle the `undefined` case, the same way you would any other signal that starts empty.

Keep the compute function **pure**: it should derive a value, not perform side effects. Use an `Effect` for side effects.

A standalone `Computed` must be closed to stop recomputing and tracking its dependencies:

```ts
const sum = new Computed((effect) => effect.get(a) + effect.get(b));
// ...
sum.close();
```

More commonly, create one on a long-lived effect with `effect.computed(...)`, which closes it when that effect closes:

```ts
const signals = new Effect();
const total = signals.computed((effect) => effect.get(a) + effect.get(b));
// ... read `total` from other effects ...
signals.close(); // also closes `total`
```

### effect.cleanup

Run a cleanup function when the effect reruns or closes.

```ts
const name = new Signal("world");

const effect = new Effect((effect) => {
  const value = effect.get(name);
  console.log(`Hello, ${value}!`);

  effect.cleanup(() => console.log(`Goodbye, ${value}!`));
});
```

### effect.run

Create a nested effect that can be rerun independently.
It will be closed when the parent effect reruns or closes.

```ts
const name = new Signal("world");
const age = new Signal(20);

const effect = new Effect((effect) => {
  const n = effect.get(name);
  console.log(`Hello, ${n}!`);

  // NOTE: use the nested effect's argument, not the parent's
  effect.run((nested) => {
    const a = nested.get(age);
    console.log(`You are ${a} years old!`);
  });
});

age.set(21); // only the nested effect reruns: "You are 21 years old!"
```

### effect.abort

An `AbortSignal` that is aborted when the effect reruns or closes.
Pass it to any API that accepts an `AbortSignal` - `fetch`, `addEventListener`, streams, etc.

```ts
const url = new Signal("/api/data");

const effect = new Effect((effect) => {
  const endpoint = effect.get(url);

  effect.spawn(async () => {
    const res = await fetch(endpoint, { signal: effect.abort });
    // automatically aborted on rerun/close

    // ...
  });
});
```

### Helpers

Effects also provide lifecycle helpers that auto-cleanup:

- **`effect.set(signal, value, cleanup)`** - temporarily set the value of a signal for the duration of the effect
- **`effect.timer(fn, duration)`** - run once after a `Duration` on the `@moq/clock` clock, cancelled on cleanup
- **`effect.interval(fn, period)`** - run every `Duration` period on the `@moq/clock` clock, cancelled on cleanup
- **`effect.animate(fn)`** - `requestAnimationFrame` that cancels on cleanup
- **`effect.event(target, type, fn)`** - `addEventListener` that removes on cleanup/rerun via `AbortSignal`
- **`effect.subscribe(signal, fn)`** - shorthand: run `fn` each time `signal` changes
- **`effect.getAll(signals)`** - get the values of multiple signals, only if they are all truthy

## Framework Integrations

### React

```ts
import { useValue, useSignal } from "@moq/signals/react";

function Component() {
  const value = useValue(count); // read-only
  const [value2, setValue2] = useSignal(count); // read-write; the setter stores values as given
  count.update((n) => n + 1); // transform with update, not the setter
}
```
